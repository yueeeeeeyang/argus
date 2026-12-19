//! 本机 SSH/SFTP 回归服务器：延迟 WRITE 确认，验证真实 libssh2 的并行在途写入。

use std::net::{SocketAddr, TcpListener, TcpStream};
use std::path::Path;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use russh::server::{Auth, ChannelOpenHandle, Handler, Msg, Session};
use russh::{Channel, ChannelId};

use super::*;
use crate::remote::transfer::copy_with_progress;

const ACK_DELAY: Duration = Duration::from_millis(60);

#[derive(Default)]
struct UploadObservation {
    content: Vec<u8>,
    outstanding_bytes: usize,
    peak_outstanding_bytes: usize,
    is_closed: bool,
}

struct SftpTestSession {
    incoming: Vec<u8>,
    observation: Arc<Mutex<UploadObservation>>,
    acknowledgements: tokio::task::JoinSet<Result<()>>,
}

impl Handler for SftpTestSession {
    type Error = anyhow::Error;

    async fn auth_none(&mut self, _: &str) -> Result<Auth> {
        Ok(Auth::Accept)
    }

    async fn channel_open_session(
        &mut self,
        _: Channel<Msg>,
        reply: ChannelOpenHandle,
        _: &mut Session,
    ) -> Result<()> {
        reply.accept().await;
        Ok(())
    }

    async fn subsystem_request(
        &mut self,
        channel: ChannelId,
        name: &str,
        session: &mut Session,
    ) -> Result<()> {
        assert_eq!(name, "sftp");
        session.channel_success(channel)?;
        Ok(())
    }

    async fn data(
        &mut self,
        channel: ChannelId,
        bytes: &[u8],
        session: &mut Session,
    ) -> Result<()> {
        while let Some(result) = self.acknowledgements.try_join_next() {
            result??;
        }
        self.incoming.extend_from_slice(bytes);
        while self.incoming.len() >= 4 {
            let length = u32::from_be_bytes(self.incoming[..4].try_into().unwrap()) as usize;
            assert!(length <= 64 * 1024, "客户端 SFTP 包不得超过测试边界");
            if self.incoming.len() < length + 4 {
                break;
            }
            let packet: Vec<u8> = self.incoming.drain(..length + 4).skip(4).collect();
            let mut payload = Cursor::new(&packet[1..]);
            if packet[0] == 1 {
                assert_eq!(read_u32(&mut payload), 3);
                session.data(channel, frame(vec![2, 0, 0, 0, 3]))?;
                continue;
            }
            let request = read_u32(&mut payload);
            match packet[0] {
                3 => {
                    // 测试文件只写内存，不解析路径到本机文件系统。
                    let mut response = vec![102];
                    response.extend_from_slice(&request.to_be_bytes());
                    response.extend_from_slice(&1_u32.to_be_bytes());
                    response.push(b'f');
                    session.data(channel, frame(response))?;
                }
                6 => {
                    let handle = read_string(&mut payload);
                    assert_eq!(handle, b"f");
                    let mut offset = [0; 8];
                    payload.read_exact(&mut offset).unwrap();
                    let content = read_string(&mut payload);
                    let length = content.len();
                    {
                        let mut observation = self.observation.lock().unwrap();
                        assert_eq!(
                            u64::from_be_bytes(offset),
                            observation.content.len() as u64,
                            "远端偏移必须连续"
                        );
                        observation.content.extend(content);
                        observation.outstanding_bytes += length;
                        observation.peak_outstanding_bytes = observation
                            .peak_outstanding_bytes
                            .max(observation.outstanding_bytes);
                    }
                    let sender = session.handle();
                    let observation = self.observation.clone();
                    // 每包独立延迟 ACK，接收后续包不等待，模拟存在 RTT 的流水线服务器。
                    self.acknowledgements.spawn(async move {
                        tokio::time::sleep(ACK_DELAY).await;
                        sender
                            .data(channel, status_ok(request))
                            .await
                            .map_err(|_| anyhow::anyhow!("测试 SFTP 确认发送失败"))?;
                        observation.lock().unwrap().outstanding_bytes -= length;
                        Ok(())
                    });
                }
                4 => {
                    while let Some(result) = self.acknowledgements.join_next().await {
                        result??;
                    }
                    self.observation.lock().unwrap().is_closed = true;
                    session.data(channel, status_ok(request))?;
                }
                kind => panic!("测试服务器收到不支持的 SFTP 请求：{kind}"),
            }
        }
        Ok(())
    }
}

fn read_u32(reader: &mut impl Read) -> u32 {
    let mut bytes = [0; 4];
    reader.read_exact(&mut bytes).unwrap();
    u32::from_be_bytes(bytes)
}

fn read_string(reader: &mut impl Read) -> Vec<u8> {
    let size = read_u32(reader) as usize;
    assert!(size <= 64 * 1024);
    let mut bytes = vec![0; size];
    reader.read_exact(&mut bytes).unwrap();
    bytes
}

fn frame(payload: Vec<u8>) -> Vec<u8> {
    let mut packet = (payload.len() as u32).to_be_bytes().to_vec();
    packet.extend(payload);
    packet
}

fn status_ok(request: u32) -> Vec<u8> {
    let mut packet = vec![101];
    packet.extend_from_slice(&request.to_be_bytes());
    // 状态 OK、空说明、空语言标签。
    packet.extend_from_slice(&[0; 12]);
    frame(packet)
}

/// 建立只监听回环地址的临时 SSH 服务；随机主机密钥仅保留在本次测试内存中。
fn start_server(
    observations: Vec<Arc<Mutex<UploadObservation>>>,
) -> (SocketAddr, Vec<u8>, std::thread::JoinHandle<()>) {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let address = listener.local_addr().unwrap();
    listener.set_nonblocking(true).unwrap();
    let mut seed = [0; 32];
    getrandom::fill(&mut seed).unwrap();
    let key: russh::keys::PrivateKey =
        russh::keys::ssh_key::private::Ed25519Keypair::from_seed(&seed).into();
    let public_key = key.public_key().to_bytes().unwrap();
    let task = std::thread::spawn(move || {
        let runtime = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap();
        runtime.block_on(async move {
            let listener = tokio::net::TcpListener::from_std(listener).unwrap();
            let config = Arc::new(russh::server::Config {
                keys: vec![key],
                inactivity_timeout: Some(Duration::from_secs(10)),
                ..Default::default()
            });
            for observation in observations {
                let (socket, _) = tokio::time::timeout(Duration::from_secs(10), listener.accept())
                    .await
                    .unwrap()
                    .unwrap();
                socket.set_nodelay(true).unwrap();
                let handler = SftpTestSession {
                    incoming: Vec::new(),
                    observation,
                    acknowledgements: tokio::task::JoinSet::new(),
                };
                let session = russh::server::run_stream(config.clone(), socket, handler)
                    .await
                    .unwrap();
                tokio::time::timeout(Duration::from_secs(10), session)
                    .await
                    .unwrap()
                    .unwrap();
            }
        });
    });
    (address, public_key, task)
}

#[test]
fn upload_pipelines_real_sftp_writes_and_matches_remote_contents() {
    let baseline = Arc::new(Mutex::new(UploadObservation::default()));
    let optimized = Arc::new(Mutex::new(UploadObservation::default()));
    let large_file = Arc::new(Mutex::new(UploadObservation::default()));
    let (address, public_key, server) = start_server(vec![
        baseline.clone(),
        optimized.clone(),
        large_file.clone(),
    ]);
    let content: Vec<u8> = (0..2 * 1024 * 1024 + 17)
        .map(|index| (index % 251) as u8)
        .collect();
    let mut durations = Vec::new();
    let large_content: Vec<u8> = (0..UPLOAD_WINDOW_BYTES * 3 + 17)
        .map(|index| (index % 251) as u8)
        .collect();
    for (is_optimized, content, observation) in [
        (false, &content, &baseline),
        (true, &content, &optimized),
        (true, &large_content, &large_file),
    ] {
        let socket = TcpStream::connect_timeout(&address, Duration::from_secs(5)).unwrap();
        socket.set_nodelay(true).unwrap();
        let mut session = ssh2::Session::new().unwrap();
        session.set_timeout(5_000);
        session.set_tcp_stream(socket);
        session.handshake().unwrap();
        assert_eq!(session.host_key().unwrap().0, public_key);
        // libssh2 的 none 认证成功可返回空列表或错误；必须以 authenticated 验证结果。
        let authentication = session.auth_methods("test");
        assert!(
            session.authenticated(),
            "测试 SSH 认证失败：{authentication:?}"
        );
        let sftp = session.sftp().unwrap();
        let mut remote = sftp.create(Path::new("test.bin")).unwrap();
        let (mut progress, received) = test_reporter();
        progress
            .start_file("test.bin", Some(content.len() as u64))
            .unwrap();
        let started = Instant::now();
        if is_optimized {
            upload_with_progress(
                &mut Cursor::new(&content),
                &mut remote,
                content.len() as u64,
                &WorkerCancellation::default(),
                &mut progress,
            )
            .unwrap();
        } else {
            copy_with_progress(
                &mut Cursor::new(&content),
                &mut remote,
                &WorkerCancellation::default(),
                &mut progress,
            )
            .unwrap();
        }
        remote.close().unwrap();
        durations.push(started.elapsed());
        progress.finish_file().unwrap();
        let mut last = None;
        while let Ok(event) = received.try_recv() {
            last = Some(event);
        }
        let complete = last.unwrap();
        assert!(complete.is_complete);
        assert_eq!(complete.transferred_bytes, content.len() as u64);
        drop(remote);
        drop(sftp);
        session.disconnect(None, "测试结束", None).unwrap();
        let observation = observation.lock().unwrap();
        assert_eq!(&observation.content, content);
        assert_eq!(observation.outstanding_bytes, 0);
        assert!(observation.is_closed);
        assert!(observation.peak_outstanding_bytes <= UPLOAD_WINDOW_BYTES);
    }
    server.join().unwrap();
    assert!(baseline.lock().unwrap().peak_outstanding_bytes <= 64 * 1024);
    assert!(
        optimized.lock().unwrap().peak_outstanding_bytes > 64 * 1024,
        "真实 SFTP 必须突破原先 64 KiB 在途上限"
    );
    eprintln!(
        "SFTP 对比（每包确认延迟 60 ms，{} 字节）：原逻辑 {:?}，流水线 {:?}，提升 {:.1} 倍",
        content.len(),
        durations[0],
        durations[1],
        durations[0].as_secs_f64() / durations[1].as_secs_f64()
    );
    eprintln!(
        "SFTP 大文件连续补充（{} 字节）：{:?}",
        large_content.len(),
        durations[2]
    );
}
