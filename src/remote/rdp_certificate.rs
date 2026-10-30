//! RDP 证书例外只作用于用户确认的连接端点和叶证书；TLS 握手签名仍由严格验证器检查。

use std::net::{IpAddr, Ipv4Addr, Ipv6Addr};
use std::sync::{Arc, Mutex};

use anyhow::{Context as _, Result, anyhow, bail};
use chrono::{DateTime, Utc};
use rustls::pki_types::{CertificateDer, ServerName};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use x509_parser::extensions::GeneralName;
use x509_parser::prelude::{FromDer, X509Certificate};

use super::connection::RdpLinkConfig;

const MAX_CERTIFICATE_BYTES: usize = 64 * 1024;

/// 只允许确认未知签发机构和地址不匹配；有效期、用途、格式与签名错误不可忽略。
#[derive(Clone, Copy, Debug, Deserialize, Eq, Ord, PartialEq, PartialOrd, Serialize)]
#[serde(rename_all = "snake_case")]
pub(crate) enum RdpCertificateFailure {
    UnknownIssuer,
    NameMismatch,
}

impl RdpCertificateFailure {
    pub(crate) fn label(self) -> &'static str {
        match self {
            Self::UnknownIssuer => "无法建立受信任的证书链（签发机构未知或中间证书缺失）",
            Self::NameMismatch => "访问地址与证书允许的域名或 IP 不匹配",
        }
    }
}

/// 配置层将记录绑定到单个链接；记录内再次限定地址、端口、指纹和允许的异常。
#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
pub(crate) struct RdpCertificateTrust {
    pub host: String,
    pub port: u16,
    pub fingerprint: String,
    pub allowed_failures: Vec<RdpCertificateFailure>,
}

impl RdpCertificateTrust {
    pub(crate) fn is_valid(&self) -> bool {
        let Some(digest) = self.fingerprint.strip_prefix("SHA256:") else {
            return false;
        };
        self.port != 0
            && canonical_host(&self.host).as_deref() == Some(self.host.as_str())
            && digest.len() == 64
            && digest
                .bytes()
                .all(|byte| byte.is_ascii_digit() || (b'a'..=b'f').contains(&byte))
            && !self.allowed_failures.is_empty()
            && self
                .allowed_failures
                .iter()
                .enumerate()
                .all(|(index, failure)| !self.allowed_failures[..index].contains(failure))
    }

    pub(crate) fn matches_endpoint(&self, host: &str, port: u16) -> bool {
        self.is_valid() && self.port == port && canonical_host(host).as_deref() == Some(&self.host)
    }
}

/// 一次失败握手的公开信息，不包含凭据或证书私钥。
#[derive(Clone, Debug, Eq, PartialEq)]
pub(crate) struct RdpCertificatePrompt {
    pub request_id: String,
    pub host: String,
    pub port: u16,
    pub fingerprint: String,
    pub subject: String,
    pub issuer: String,
    pub subject_alt_names: Vec<String>,
    pub not_before: String,
    pub not_after: String,
    pub failures: Vec<RdpCertificateFailure>,
    pub previous_fingerprint: Option<String>,
}

impl RdpCertificatePrompt {
    /// 调用方必须先比对当前会话的完整挑战，避免旧弹窗批准新握手。
    pub(crate) fn trust(&self) -> RdpCertificateTrust {
        RdpCertificateTrust {
            host: self.host.clone(),
            port: self.port,
            fingerprint: self.fingerprint.clone(),
            allowed_failures: self.failures.clone(),
        }
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) enum RdpCertificateDecision {
    Reject,
    TrustOnce,
    TrustPermanently,
}

type CertificateCallback = Arc<dyn Fn(&[u8], &str, &str) -> bool + Send + Sync>;

/// 回调不等待用户：先中止握手并释放连接，再通过 UI 确认后启动新的会话。
#[derive(Clone)]
pub(crate) struct RdpCertificateVerifier {
    host: String,
    port: u16,
    trusted: Option<RdpCertificateTrust>,
    pending: Arc<Mutex<Option<RdpCertificatePrompt>>>,
}

impl RdpCertificateVerifier {
    pub(crate) fn new(config: &RdpLinkConfig) -> Result<Self> {
        let host = canonical_host(&config.host).ok_or_else(|| anyhow!("RDP 主机地址无效"))?;
        if config.port == 0 {
            bail!("RDP 端口无效");
        }
        if config
            .trusted_certificate
            .as_ref()
            .is_some_and(|trust| !trust.matches_endpoint(&host, config.port))
        {
            bail!("RDP 证书信任记录与当前连接地址不一致，请重新确认");
        }
        // IronRDP 使用默认 Rustls builder；依赖同时启用 ring 和 aws-lc 时必须显式选择。
        // 另一个连接可能并发完成安装，此时保留已有实现，不能重置进程中的 TLS 状态。
        if rustls::crypto::CryptoProvider::get_default().is_none()
            && rustls::crypto::ring::default_provider()
                .install_default()
                .is_err()
            && rustls::crypto::CryptoProvider::get_default().is_none()
        {
            bail!("无法初始化 RDP TLS 加密实现");
        }
        Ok(Self {
            host,
            port: config.port,
            trusted: config.trusted_certificate.clone(),
            pending: Arc::new(Mutex::new(None)),
        })
    }

    /// 网络目的地址和证书比较必须使用同一规范形式，尤其是 IPv6 和国际化域名。
    pub(crate) fn host(&self) -> &str {
        &self.host
    }

    /// IronRDP 的回调扩展严格证书校验，不会替换 TLS 1.2/1.3 握手签名验证。
    pub(crate) fn callback(&self) -> CertificateCallback {
        let verifier = self.clone();
        Arc::new(move |der, endpoint, error| verifier.verify_exception(der, endpoint, error))
    }

    pub(crate) fn take_pending(&self) -> Option<RdpCertificatePrompt> {
        match self.pending.lock() {
            Ok(mut pending) => pending.take(),
            Err(_) => {
                eprintln!(
                    "[ERROR] RDP 证书审批状态已损坏，地址={}:{}",
                    self.host, self.port
                );
                None
            }
        }
    }

    fn verify_exception(&self, der: &[u8], endpoint: &str, error: &str) -> bool {
        let Ok(mut pending) = self.pending.lock() else {
            eprintln!(
                "[ERROR] RDP 证书审批状态已损坏，地址={}:{}",
                self.host, self.port
            );
            return false;
        };
        *pending = None;
        let endpoint = endpoint
            .rsplit_once(':')
            .and_then(|(host, port)| Some((canonical_host(host)?, port.parse::<u16>().ok()?)));
        if endpoint != Some((self.host.clone(), self.port)) {
            eprintln!(
                "[WARN] 拒绝 RDP 证书确认：连接地址发生变化，原地址={}:{}",
                self.host, self.port
            );
            return false;
        }
        let Some(failure) = eligible_failure(error) else {
            return false;
        };
        let prompt = match self.parse_prompt(der, failure) {
            Ok(prompt) => prompt,
            Err(error) => {
                eprintln!(
                    "[WARN] 拒绝 RDP 证书确认，地址={}:{}，原因={error}",
                    self.host, self.port
                );
                return false;
            }
        };
        if self.trusted.as_ref().is_some_and(|trust| {
            trust.fingerprint == prompt.fingerprint
                && prompt
                    .failures
                    .iter()
                    .all(|failure| trust.allowed_failures.contains(failure))
        }) {
            return true;
        }
        *pending = Some(prompt);
        false
    }

    fn parse_prompt(
        &self,
        der: &[u8],
        failure: RdpCertificateFailure,
    ) -> Result<RdpCertificatePrompt> {
        if der.len() > MAX_CERTIFICATE_BYTES {
            bail!("证书超过大小限制");
        }
        let (remaining, certificate) =
            X509Certificate::from_der(der).map_err(|_| anyhow!("证书编码无效"))?;
        if !remaining.is_empty() || !certificate.validity().is_valid() {
            bail!("证书编码或有效期无效");
        }
        if certificate
            .extended_key_usage()
            .map_err(|_| anyhow!("证书用途扩展无效"))?
            .is_some_and(|usage| !usage.value.server_auth && !usage.value.any)
        {
            bail!("证书不允许用于服务器身份验证");
        }
        if certificate
            .key_usage()
            .map_err(|_| anyhow!("证书密钥用途扩展无效"))?
            .is_some_and(|usage| !usage.value.digital_signature())
        {
            bail!("证书不允许用于握手签名");
        }
        // 未知签发者可能掩盖自签名证书的坏签名，独立验证后才能允许用户固定其指纹。
        if certificate.subject() == certificate.issuer() {
            certificate
                .verify_signature(None)
                .map_err(|_| anyhow!("自签名证书签名无效"))?;
        }
        let mut failures = vec![failure];
        let certificate_der = CertificateDer::from(der);
        let parsed = rustls::server::ParsedCertificate::try_from(&certificate_der)
            .context("证书结构无效")?;
        let server_name = ServerName::try_from(self.host.clone()).context("证书校验主机无效")?;
        match rustls::client::verify_server_name(&parsed, &server_name) {
            Ok(()) => {}
            Err(rustls::Error::InvalidCertificate(
                rustls::CertificateError::NotValidForName
                | rustls::CertificateError::NotValidForNameContext { .. },
            )) => {
                if !failures.contains(&RdpCertificateFailure::NameMismatch) {
                    failures.push(RdpCertificateFailure::NameMismatch);
                }
            }
            Err(error) => return Err(error).context("证书名称校验失败"),
        }
        let subject_alt_names = certificate
            .subject_alternative_name()
            .map_err(|_| anyhow!("证书名称扩展无效"))?
            .map(|extension| {
                extension
                    .value
                    .general_names
                    .iter()
                    .filter_map(|name| match name {
                        GeneralName::DNSName(name) => Some((*name).to_owned()),
                        GeneralName::IPAddress(bytes) if bytes.len() == 4 => {
                            Some(Ipv4Addr::new(bytes[0], bytes[1], bytes[2], bytes[3]).to_string())
                        }
                        GeneralName::IPAddress(bytes) if bytes.len() == 16 => {
                            let mut octets = [0; 16];
                            octets.copy_from_slice(bytes);
                            Some(Ipv6Addr::from(octets).to_string())
                        }
                        _ => None,
                    })
                    .collect()
            })
            .unwrap_or_default();
        let display_time = |timestamp| {
            DateTime::<Utc>::from_timestamp(timestamp, 0)
                .map(|time| time.format("%Y-%m-%d %H:%M:%S UTC").to_string())
                .ok_or_else(|| anyhow!("证书有效期无法显示"))
        };
        Ok(RdpCertificatePrompt {
            request_id: uuid::Uuid::new_v4().to_string(),
            host: self.host.clone(),
            port: self.port,
            fingerprint: format!("SHA256:{}", hex::encode(Sha256::digest(der))),
            subject: certificate.subject().to_string(),
            issuer: certificate.issuer().to_string(),
            subject_alt_names,
            not_before: display_time(certificate.validity().not_before.timestamp())?,
            not_after: display_time(certificate.validity().not_after.timestamp())?,
            failures,
            previous_fingerprint: self.trusted.as_ref().map(|trust| trust.fingerprint.clone()),
        })
    }
}

/// 固定版本的 IronRDP 只暴露 Rustls 错误文本；白名单精确匹配，其他原因全部失败关闭。
fn eligible_failure(error: &str) -> Option<RdpCertificateFailure> {
    match error {
        "invalid peer certificate: UnknownIssuer" => Some(RdpCertificateFailure::UnknownIssuer),
        "invalid peer certificate: NotValidForName" => Some(RdpCertificateFailure::NameMismatch),
        _ if error.starts_with("invalid peer certificate: certificate not valid for name ") => {
            Some(RdpCertificateFailure::NameMismatch)
        }
        _ => None,
    }
}

/// 保持主机名、IPv4 和 IPv6 的唯一比较形式，不接受路径、凭据或额外端口。
fn canonical_host(host: &str) -> Option<String> {
    let host = host.trim();
    let host = host
        .strip_prefix('[')
        .and_then(|host| host.strip_suffix(']'))
        .unwrap_or(host);
    if let Ok(address) = host.parse::<IpAddr>() {
        return Some(address.to_string());
    }
    match url::Host::parse(host).ok()? {
        url::Host::Domain(name) if !name.is_empty() => Some(name),
        url::Host::Ipv4(address) => Some(address.to_string()),
        url::Host::Ipv6(address) => Some(address.to_string()),
        _ => None,
    }
}

#[cfg(test)]
mod tests;
