//! 验证证书例外的端点、指纹、错误类型和持久化边界。

use rcgen::{CertificateParams, ExtendedKeyUsagePurpose, KeyPair, date_time_ymd};

use super::*;
use crate::remote::connection::{ConnectionConfig, ConnectionValidationError};

fn config() -> RdpLinkConfig {
    RdpLinkConfig {
        host: "rdp.example.test".into(),
        username: "测试用户".into(),
        password: uuid::Uuid::new_v4().to_string(),
        ..Default::default()
    }
}

fn certificate(params: CertificateParams) -> Vec<u8> {
    params
        .self_signed(&KeyPair::generate().unwrap())
        .unwrap()
        .der()
        .to_vec()
}

fn params() -> CertificateParams {
    let mut params = CertificateParams::new(vec!["rdp.example.test".into()]).unwrap();
    params.extended_key_usages = vec![ExtendedKeyUsagePurpose::ServerAuth];
    params
}

fn unknown_issuer() -> String {
    rustls::Error::InvalidCertificate(rustls::CertificateError::UnknownIssuer).to_string()
}

fn prompt(config: &RdpLinkConfig, der: &[u8]) -> RdpCertificatePrompt {
    let verifier = RdpCertificateVerifier::new(config).unwrap();
    assert!(!(verifier.callback())(
        der,
        "rdp.example.test:3389",
        &unknown_issuer()
    ));
    verifier.take_pending().unwrap()
}

#[test]
fn certificate_approval_requires_matching_endpoint_fingerprint_and_failures() {
    let mut config = config();
    let der = certificate(params());
    let initial = prompt(&config, &der);
    assert_eq!(initial.failures, vec![RdpCertificateFailure::UnknownIssuer]);
    assert!(initial.previous_fingerprint.is_none());
    config.trusted_certificate = Some(initial.trust());
    let verifier = RdpCertificateVerifier::new(&config).unwrap();
    assert!((verifier.callback())(
        &der,
        "rdp.example.test:3389",
        &unknown_issuer()
    ));
    assert!(verifier.take_pending().is_none());
    for endpoint in [
        "other.example.test:3389",
        "rdp.example.test:3390",
        "rdp.example.test",
    ] {
        assert!(!(verifier.callback())(&der, endpoint, &unknown_issuer()));
        assert!(verifier.take_pending().is_none());
    }
    let replacement = certificate(params());
    assert!(!(verifier.callback())(
        &replacement,
        "rdp.example.test:3389",
        &unknown_issuer()
    ));
    let changed = verifier.take_pending().unwrap();
    assert_eq!(
        changed.previous_fingerprint.as_ref(),
        Some(&initial.fingerprint)
    );
    assert_ne!(changed.fingerprint, initial.fingerprint);
    assert_ne!(changed.request_id, initial.request_id);
    assert!(verifier.take_pending().is_none());
    config.host = "other.example.test".into();
    assert!(RdpCertificateVerifier::new(&config).is_err());
}

#[test]
fn issuer_failure_also_checks_names_and_new_failures_require_confirmation() {
    let mut config = config();
    let der = certificate(CertificateParams::new(vec!["other.example.test".into()]).unwrap());
    let challenge = prompt(&config, &der);
    assert_eq!(
        challenge.failures,
        vec![
            RdpCertificateFailure::UnknownIssuer,
            RdpCertificateFailure::NameMismatch
        ]
    );
    let mut trust = challenge.trust();
    trust.allowed_failures = vec![RdpCertificateFailure::UnknownIssuer];
    config.trusted_certificate = Some(trust);
    let verifier = RdpCertificateVerifier::new(&config).unwrap();
    assert!(!(verifier.callback())(
        &der,
        "rdp.example.test:3389",
        &unknown_issuer()
    ));
    assert!(verifier.take_pending().is_some());
    config.trusted_certificate = Some(challenge.trust());
    assert!((RdpCertificateVerifier::new(&config).unwrap().callback())(
        &der,
        "rdp.example.test:3389",
        &unknown_issuer()
    ));
}

#[test]
fn invalid_dates_usage_encoding_and_self_signatures_cannot_be_approved() {
    let mut invalid_certificates = Vec::new();
    for (before, after) in [(2000, 2001), (4090, 4091)] {
        let mut params = params();
        params.not_before = date_time_ymd(before, 1, 1);
        params.not_after = date_time_ymd(after, 1, 1);
        invalid_certificates.push(certificate(params));
    }
    let mut wrong_usage = params();
    wrong_usage.extended_key_usages = vec![ExtendedKeyUsagePurpose::ClientAuth];
    invalid_certificates.push(certificate(wrong_usage));
    let mut bad_signature = certificate(params());
    *bad_signature.last_mut().unwrap() ^= 1;
    invalid_certificates.push(bad_signature);
    let mut extra_bytes = certificate(params());
    extra_bytes.push(0);
    invalid_certificates.extend([extra_bytes, vec![0], vec![0; MAX_CERTIFICATE_BYTES + 1]]);
    for der in invalid_certificates {
        let mut config = config();
        config.trusted_certificate = Some(RdpCertificateTrust {
            host: config.host.clone(),
            port: config.port,
            fingerprint: format!("SHA256:{}", hex::encode(Sha256::digest(&der))),
            allowed_failures: vec![
                RdpCertificateFailure::UnknownIssuer,
                RdpCertificateFailure::NameMismatch,
            ],
        });
        let verifier = RdpCertificateVerifier::new(&config).unwrap();
        assert!(!(verifier.callback())(
            &der,
            "rdp.example.test:3389",
            &unknown_issuer()
        ));
        assert!(verifier.take_pending().is_none());
    }
}

#[test]
fn only_explicit_rustls_certificate_errors_can_enter_approval() {
    use rustls::{CertificateError, Error};
    for error in [
        CertificateError::Expired,
        CertificateError::NotValidYet,
        CertificateError::BadSignature,
        CertificateError::BadEncoding,
        CertificateError::InvalidPurpose,
        CertificateError::UnhandledCriticalExtension,
    ] {
        assert!(eligible_failure(&Error::InvalidCertificate(error).to_string()).is_none());
    }
    assert_eq!(
        eligible_failure(&unknown_issuer()),
        Some(RdpCertificateFailure::UnknownIssuer)
    );
    for error in [
        CertificateError::NotValidForName,
        CertificateError::NotValidForNameContext {
            expected: ServerName::try_from("rdp.example.test").unwrap(),
            presented: vec![],
        },
    ] {
        assert_eq!(
            eligible_failure(&Error::InvalidCertificate(error).to_string()),
            Some(RdpCertificateFailure::NameMismatch)
        );
    }
    for error in [
        "UnknownIssuer",
        "other: UnknownIssuer",
        "invalid peer certificate: UnknownIssuer and BadSignature",
    ] {
        assert!(eligible_failure(error).is_none());
    }
}

#[test]
fn endpoint_normalization_preserves_scope_and_rejects_invalid_trust() {
    let mut trust = prompt(&config(), &certificate(params())).trust();
    assert!(trust.matches_endpoint("RDP.EXAMPLE.TEST", 3389));
    assert!(!trust.matches_endpoint("rdp.example.test", 3390));
    trust.host = "2001:db8::1".into();
    assert!(trust.matches_endpoint("[2001:db8:0::1]", 3389));
    trust.allowed_failures.clear();
    assert!(!trust.is_valid());
    trust.allowed_failures = vec![RdpCertificateFailure::UnknownIssuer; 2];
    assert!(!trust.is_valid());
    trust.allowed_failures.truncate(1);
    trust.fingerprint.push('0');
    assert!(!trust.is_valid());
    for host in [
        "",
        "rdp.example.test/path",
        "user@rdp.example.test",
        "rdp.example.test:3389",
    ] {
        assert!(canonical_host(host).is_none());
    }
}

#[test]
fn persisted_trust_is_per_link_and_is_cleared_on_endpoint_changes() {
    let rdp = config();
    let trust = prompt(&rdp, &certificate(params())).trust();
    let mut connections = ConnectionConfig::default();
    let link_id = connections
        .add_rdp_link(None, "桌面一", rdp.clone())
        .unwrap();
    let other_id = connections
        .add_rdp_link(None, "桌面二", rdp.clone())
        .unwrap();
    connections
        .trust_rdp_certificate(link_id, trust.clone())
        .unwrap();
    assert!(
        connections
            .link(other_id)
            .unwrap()
            .rdp
            .as_ref()
            .unwrap()
            .trusted_certificate
            .is_none()
    );
    let serialized = serde_json::to_string(&connections).unwrap();
    assert!(!serialized.contains(&rdp.password));
    let reloaded: ConnectionConfig = serde_json::from_str(&serialized).unwrap();
    assert_eq!(
        reloaded.links[0]
            .rdp
            .as_ref()
            .unwrap()
            .trusted_certificate
            .as_ref(),
        Some(&trust)
    );
    connections
        .update_rdp_link(link_id, "新名称", rdp.clone())
        .unwrap();
    assert_eq!(
        connections
            .link(link_id)
            .unwrap()
            .rdp
            .as_ref()
            .unwrap()
            .trusted_certificate
            .as_ref(),
        Some(&trust)
    );
    let mut changed = rdp;
    changed.port += 1;
    connections
        .update_rdp_link(link_id, "新名称", changed)
        .unwrap();
    assert!(
        connections
            .link(link_id)
            .unwrap()
            .rdp
            .as_ref()
            .unwrap()
            .trusted_certificate
            .is_none()
    );
    assert_eq!(
        connections.trust_rdp_certificate(link_id, trust),
        Err(ConnectionValidationError::RdpCertificateEndpointMismatch)
    );
}

#[test]
fn missing_trust_defaults_to_strict_and_normalization_removes_invalid_pins() {
    let serialized = serde_json::to_value(config()).unwrap();
    assert!(serialized.get("trusted_certificate").is_none());
    let deserialized: RdpLinkConfig = serde_json::from_value(serialized).unwrap();
    assert!(deserialized.trusted_certificate.is_none());
    let mut rdp = config();
    rdp.trusted_certificate = Some(prompt(&rdp, &certificate(params())).trust());
    let mut connections = ConnectionConfig::default();
    let link_id = connections.add_rdp_link(None, "桌面", rdp).unwrap();
    connections.links[0].rdp.as_mut().unwrap().host = "other.example.test".into();
    assert!(
        connections
            .normalized()
            .link(link_id)
            .unwrap()
            .rdp
            .as_ref()
            .unwrap()
            .trusted_certificate
            .is_none()
    );
}

#[test]
fn stale_approval_cannot_target_missing_or_non_rdp_links() {
    let rdp = config();
    let trust = prompt(&rdp, &certificate(params())).trust();
    let mut connections = ConnectionConfig::default();
    assert_eq!(
        connections.trust_rdp_certificate(42, trust.clone()),
        Err(ConnectionValidationError::NodeNotFound)
    );
    let id = connections.add_rdp_link(None, "桌面", rdp).unwrap();
    connections.links[0].rdp = None;
    assert_eq!(
        connections.trust_rdp_certificate(id, trust),
        Err(ConnectionValidationError::RdpCertificateEndpointMismatch)
    );
}
