//! RDP 连接与输入回归只使用本机临时端口，测试凭据在运行时生成。

use std::io::Read as _;
use std::net::TcpListener;
use std::time::Instant;

use super::*;

fn key_command(is_pressed: bool) -> RdpInputCommand {
    if is_pressed {
        RdpInputCommand::KeyDown {
            key: "a".into(),
            key_char: Some("a".into()),
            modifiers: RdpKeyModifiers::default(),
        }
    } else {
        RdpInputCommand::KeyUp {
            key: "a".into(),
            modifiers: RdpKeyModifiers::default(),
        }
    }
}

#[test]
fn full_downstream_queue_preserves_key_release_until_capacity_returns() {
    let (sender, mut receiver) = RdpInputSender::channel(1);
    let mut state = RdpInputState::default();
    let mut pending = Some(key_command(true));
    flush_pending_input(&mut pending, &mut state, &sender).unwrap();
    assert!(pending.is_none());
    pending = Some(key_command(false));
    for _ in 0..20 {
        flush_pending_input(&mut pending, &mut state, &sender).unwrap();
    }
    assert!(pending.is_some());
    assert!(state.pressed_keys.contains_key("a"));
    assert!(
        matches!(receiver.try_recv().unwrap(), RdpInputEvent::FastPath(events)
        if matches!(events[0], FastPathInputEvent::UnicodeKeyboardEvent(flags, _) if !flags.contains(KeyboardFlags::RELEASE)))
    );
    flush_pending_input(&mut pending, &mut state, &sender).unwrap();
    assert!(pending.is_none());
    assert!(state.pressed_keys.is_empty());
    assert!(
        matches!(receiver.try_recv().unwrap(), RdpInputEvent::FastPath(events)
        if matches!(events[0], FastPathInputEvent::UnicodeKeyboardEvent(flags, _) if flags.contains(KeyboardFlags::RELEASE)))
    );
    drop(receiver);
    pending = Some(key_command(true));
    assert!(flush_pending_input(&mut pending, &mut state, &sender).is_err());
    assert!(pending.is_some());
}

#[test]
fn release_all_includes_mouse_buttons_and_pure_modifier_changes() {
    let mut state = RdpInputState::default();
    let modifiers = RdpKeyModifiers {
        shift: true,
        ..Default::default()
    };
    let shift = state.encode(RdpInputCommand::ModifiersChanged {
        modifiers,
        caps_lock: true,
    });
    assert!(shift.iter().any(|event| matches!(event, FastPathInputEvent::KeyboardEvent(flags, 0x2A) if !flags.contains(KeyboardFlags::RELEASE))));
    assert!(shift.iter().any(|event| matches!(event, FastPathInputEvent::SyncEvent(flags) if flags.contains(SynchronizeFlags::CAPS_LOCK))));
    for button in [
        RdpMouseButton::Left,
        RdpMouseButton::Right,
        RdpMouseButton::Middle,
    ] {
        state.encode(RdpInputCommand::MouseButton {
            button,
            is_pressed: true,
            x: 50,
            y: 70,
            modifiers,
        });
    }
    state.encode(key_command(true));
    let events = state.encode(RdpInputCommand::ReleaseAll);
    for button in [
        RdpMouseButton::Left,
        RdpMouseButton::Right,
        RdpMouseButton::Middle,
    ] {
        assert!(events.iter().any(|event| matches!(event, FastPathInputEvent::MouseEvent(mouse)
            if mouse.flags == button.pointer_flags() && mouse.x_position == 50 && mouse.y_position == 70)));
    }
    assert!(events.iter().any(|event| matches!(event, FastPathInputEvent::UnicodeKeyboardEvent(flags, _) if flags.contains(KeyboardFlags::RELEASE))));
    assert!(state.pressed_buttons.is_empty());
    assert!(state.pressed_keys.is_empty());
    assert!(state.encode(RdpInputCommand::ReleaseAll).is_empty());
}

#[test]
fn wheel_encoding_preserves_signed_units_and_boundary_values() {
    for is_vertical in [true, false] {
        for units in [-32768, -256, -255, -120, -1, 0, 1, 120, 255, 32767] {
            let mut state = RdpInputState::default();
            let events = state.encode(RdpInputCommand::Wheel {
                x: 10,
                y: 20,
                is_vertical,
                rotation_units: units,
                modifiers: RdpKeyModifiers::default(),
            });
            let FastPathInputEvent::MouseEvent(mouse) = &events[0] else {
                panic!("应编码鼠标事件")
            };
            let encoded = ironrdp::core::encode_vec(mouse).unwrap();
            let decoded = ironrdp::core::decode::<MousePdu>(&encoded).unwrap();
            assert_eq!(
                decoded.number_of_wheel_rotation_units,
                units.clamp(-256, 255)
            );
            assert!(decoded.flags.contains(if is_vertical {
                PointerFlags::VERTICAL_WHEEL
            } else {
                PointerFlags::HORIZONTAL_WHEEL
            }));
        }
    }
}

/// 只接受 TCP 并读取客户端协商，不发送任何响应；读写及接入均有独立测试截止时间。
fn blackhole_server() -> (
    u16,
    std::sync::mpsc::Receiver<()>,
    std::thread::JoinHandle<()>,
) {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    listener.set_nonblocking(true).unwrap();
    let port = listener.local_addr().unwrap().port();
    let (connected, accepted) = std::sync::mpsc::channel();
    let worker = thread::spawn(move || {
        let started = Instant::now();
        let mut socket = loop {
            match listener.accept() {
                Ok((socket, _)) => break socket,
                Err(error)
                    if error.kind() == std::io::ErrorKind::WouldBlock
                        && started.elapsed() < Duration::from_secs(3) =>
                {
                    thread::sleep(Duration::from_millis(5))
                }
                Err(error) => panic!("测试服务接入失败：{error}"),
            }
        };
        socket.set_nonblocking(false).unwrap();
        socket
            .set_read_timeout(Some(Duration::from_secs(3)))
            .unwrap();
        connected.send(()).unwrap();
        let mut buffer = [0; 4096];
        loop {
            match socket.read(&mut buffer) {
                Ok(0) => break,
                Ok(_) => {}
                Err(error) if error.kind() == std::io::ErrorKind::ConnectionReset => break,
                Err(error) => panic!("客户端未在测试截止时间内关闭黑洞连接：{error}"),
            }
        }
    });
    (port, accepted, worker)
}

fn test_config(port: u16) -> RdpLinkConfig {
    RdpLinkConfig {
        host: "127.0.0.1".into(),
        port,
        username: "test-user".into(),
        password: uuid::Uuid::new_v4().to_string(),
        ..Default::default()
    }
}

fn receive_with_deadline(
    receiver: RdpEventReceiver,
) -> Result<RdpSessionEvent, async_channel::RecvError> {
    let (sender, result) = std::sync::mpsc::channel();
    let reader = thread::spawn(move || {
        sender.send(receiver.recv_blocking()).unwrap();
    });
    let event = result
        .recv_timeout(Duration::from_secs(3))
        .expect("worker 应在测试截止时间内结束");
    reader.join().unwrap();
    event
}

#[test]
fn blackhole_connection_times_out_including_rdp_negotiation() {
    let (port, accepted, server) = blackhole_server();
    let (_input, events, _guard) =
        spawn_rdp_worker_with_timeout(1, test_config(port), Duration::from_millis(500)).unwrap();
    accepted.recv_timeout(Duration::from_secs(2)).unwrap();
    let event = receive_with_deadline(events).unwrap();
    assert!(
        matches!(event, RdpSessionEvent::Failed { message, .. } if message.contains("连接超时"))
    );
    server.join().unwrap();
}

#[test]
fn cancellation_interrupts_blackhole_connection_before_deadline() {
    let (port, accepted, server) = blackhole_server();
    let (_input, events, guard) =
        spawn_rdp_worker_with_timeout(1, test_config(port), Duration::from_secs(30)).unwrap();
    accepted.recv_timeout(Duration::from_secs(2)).unwrap();
    drop(guard);
    assert!(receive_with_deadline(events).is_err());
    server.join().unwrap();
}

#[test]
fn full_control_queue_remains_cancellable() {
    tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .unwrap()
        .block_on(async {
            let (events, _receiver) = event_channel();
            let sender = events.control_sender();
            while sender
                .try_send(RdpSessionEvent::Connected { session_id: 1 })
                .is_ok()
            {}
            let (guard, cancellation) = WorkerGuard::new(1);
            let send = send_control_event(
                &events,
                RdpSessionEvent::Connected { session_id: 1 },
                &cancellation,
            );
            let cancel = async move {
                tokio::task::yield_now().await;
                drop(guard);
            };
            let (sent, ()) = tokio::join!(send, cancel);
            assert!(!sent);
        });
}

#[test]
fn destination_uses_canonical_host_for_ipv6_and_idn() {
    for (host, expected) in [
        ("[2001:db8::1]", "2001:db8::1"),
        ("例子.测试", "xn--fsqu00a.xn--0zwm56d"),
    ] {
        let mut config = test_config(3389);
        config.host = host.into();
        let verifier = RdpCertificateVerifier::new(&config).unwrap();
        let client = build_rdp_config(&config, &verifier).unwrap();
        assert_eq!(client.destination().name(), expected);
        assert!(rustls::pki_types::ServerName::try_from(client.destination().name()).is_ok());
    }
}

/// 使用真实 X.224 与 TLS 握手验证审批边界，只记录是否收到认证阶段字节，不保存其内容。
#[test]
fn unknown_rdp_certificate_requires_approval_before_authentication() {
    use ironrdp::pdu::nego::{ConnectionConfirm, ResponseFlags, SecurityProtocol};
    use ironrdp::pdu::x224::X224;
    use rcgen::{CertificateParams, ExtendedKeyUsagePurpose, KeyPair};
    use rustls::pki_types::PrivatePkcs8KeyDer;
    use std::io::Write as _;

    // 使用相同证书但错误的握手签名密钥，模拟只复制了证书、没有私钥的冒充服务。
    #[derive(Debug)]
    struct ForgedCertificateResolver(Arc<rustls::sign::CertifiedKey>);

    impl rustls::server::ResolvesServerCert for ForgedCertificateResolver {
        fn resolve(
            &self,
            _: rustls::server::ClientHello<'_>,
        ) -> Option<Arc<rustls::sign::CertifiedKey>> {
            Some(self.0.clone())
        }
    }

    let mut params = CertificateParams::new(vec!["127.0.0.1".to_owned()]).unwrap();
    params.extended_key_usages = vec![ExtendedKeyUsagePurpose::ServerAuth];
    let key = KeyPair::generate().unwrap();
    let certificate = params.self_signed(&key).unwrap();
    let server_config = Arc::new(
        rustls::ServerConfig::builder_with_provider(Arc::new(
            rustls::crypto::ring::default_provider(),
        ))
        .with_safe_default_protocol_versions()
        .unwrap()
        .with_no_client_auth()
        .with_single_cert(
            vec![certificate.der().clone()],
            PrivatePkcs8KeyDer::from(key.serialize_der()).into(),
        )
        .unwrap(),
    );
    let wrong_key = KeyPair::generate().unwrap();
    let forged_key = rustls::sign::CertifiedKey::new(
        vec![certificate.der().clone()],
        rustls::crypto::ring::sign::any_supported_type(
            &PrivatePkcs8KeyDer::from(wrong_key.serialize_der()).into(),
        )
        .unwrap(),
    );
    let forged_config = Arc::new(
        rustls::ServerConfig::builder_with_provider(Arc::new(
            rustls::crypto::ring::default_provider(),
        ))
        .with_safe_default_protocol_versions()
        .unwrap()
        .with_no_client_auth()
        .with_cert_resolver(Arc::new(ForgedCertificateResolver(Arc::new(forged_key)))),
    );
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    listener.set_nonblocking(true).unwrap();
    let port = listener.local_addr().unwrap().port();
    let (observations, observed) = std::sync::mpsc::channel();
    let server = thread::spawn(move || {
        for configuration in [server_config.clone(), server_config, forged_config] {
            let started = Instant::now();
            let mut socket = loop {
                match listener.accept() {
                    Ok((socket, _)) => break socket,
                    Err(error)
                        if error.kind() == std::io::ErrorKind::WouldBlock
                            && started.elapsed() < Duration::from_secs(5) =>
                    {
                        thread::sleep(Duration::from_millis(5))
                    }
                    Err(error) => panic!("测试 RDP TLS 服务接入失败：{error}"),
                }
            };
            socket.set_nonblocking(false).unwrap();
            socket
                .set_read_timeout(Some(Duration::from_secs(3)))
                .unwrap();
            socket
                .set_write_timeout(Some(Duration::from_secs(3)))
                .unwrap();
            let mut header = [0; 4];
            socket.read_exact(&mut header).unwrap();
            assert_eq!(header[0], 3, "应收到 X.224 TPKT 请求");
            let length = usize::from(u16::from_be_bytes([header[2], header[3]]));
            assert!((4..=16384).contains(&length));
            let mut request = vec![0; length - 4];
            socket.read_exact(&mut request).unwrap();
            let response = X224(ConnectionConfirm::Response {
                flags: ResponseFlags::empty(),
                protocol: SecurityProtocol::HYBRID,
            });
            socket
                .write_all(&ironrdp::core::encode_vec(&response).unwrap())
                .unwrap();
            let mut tls = rustls::ServerConnection::new(configuration).unwrap();
            let mut established = true;
            while tls.is_handshaking() {
                if tls.complete_io(&mut socket).is_err() {
                    established = false;
                    break;
                }
            }
            let has_authentication_bytes = if established {
                let mut stream = rustls::StreamOwned::new(tls, socket);
                let mut buffer = [0; 8192];
                stream.read(&mut buffer).is_ok_and(|length| length > 0)
            } else {
                false
            };
            observations
                .send((established, has_authentication_bytes))
                .unwrap();
        }
    });

    let config = test_config(port);
    let (_input, events, _guard) = spawn_rdp_worker(1, config.clone()).unwrap();
    let (collected, results) = std::sync::mpsc::channel();
    let collector = thread::spawn(move || {
        let mut events_seen = Vec::new();
        while let Ok(event) = events.recv_blocking() {
            events_seen.push(event);
        }
        collected.send(events_seen).unwrap();
    });
    let mut first_events = results.recv_timeout(Duration::from_secs(5)).unwrap();
    collector.join().unwrap();
    assert_eq!(first_events.len(), 1, "证书挑战不能再被普通失败覆盖");
    let RdpSessionEvent::CertificateRequired { prompt, .. } = first_events.remove(0) else {
        panic!("未知证书应进入显式确认流程")
    };
    assert_eq!(
        observed.recv_timeout(Duration::from_secs(3)).unwrap(),
        (false, false),
        "确认前不得进入 TLS 认证通道"
    );

    let mut trusted = config;
    trusted.trusted_certificate = Some(prompt.trust());
    let (_input, events, _guard) = spawn_rdp_worker(2, trusted.clone()).unwrap();
    let completed = receive_with_deadline(events).unwrap();
    assert!(
        matches!(
            completed,
            RdpSessionEvent::Failed { .. } | RdpSessionEvent::Closed { .. }
        ),
        "测试服务仅提供 TLS，认证阶段应正常结束而非重复证书审批"
    );
    assert_eq!(
        observed.recv_timeout(Duration::from_secs(3)).unwrap(),
        (true, true),
        "确认后应通过 TLS 并开始 CredSSP 协商"
    );
    let (_input, events, _guard) = spawn_rdp_worker(3, trusted).unwrap();
    let event = receive_with_deadline(events).unwrap();
    assert!(
        matches!(&event, RdpSessionEvent::Failed { message, .. } if message.contains("BadSignature")),
        "已确认指纹也必须拒绝错误的 TLS 握手签名，实际事件={event:?}"
    );
    assert_eq!(
        observed.recv_timeout(Duration::from_secs(3)).unwrap(),
        (false, false),
        "冒充服务不得建立认证通道"
    );
    server.join().unwrap();
}
