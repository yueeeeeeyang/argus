//! 文件职责：封装基于 IronRDP 的远程桌面会话、输入事件编码和后台 worker。
//! 创建日期：2026-10-29
//! 修改日期：2026-10-29
//! 作者：Argus 开发团队
//! 主要功能：在独立 Tokio 线程中运行 RDP 客户端，把桌面帧转换为 BGRA 并回传 UI，
//! 同时把键盘、鼠标和滚轮事件编码为 RDP FastPath 输入。

use std::collections::HashMap;
use std::sync::Arc;
use std::thread;
use std::time::Duration;

use anyhow::{Context as _, Result};
use gpui::{RenderImage, ScrollHandle};
use ironrdp::client::config::{ConfigBuilder, Destination};
use ironrdp::client::output_channel::output_channel;
use ironrdp::client::rdp::{RdpClient, RdpInputEvent, RdpInputSender, RdpOutputEvent};
use ironrdp::input::Scancode;
use ironrdp::pdu::input::MousePdu;
use ironrdp::pdu::input::fast_path::{FastPathInputEvent, KeyboardFlags, SynchronizeFlags};
use ironrdp::pdu::input::mouse::PointerFlags;
use ironrdp::pdu::rdp::capability_sets::MajorPlatformType;
use smallvec::SmallVec;
use tokio::sync::mpsc;

mod event_channel;
pub(crate) use event_channel::RdpEventReceiver;
use event_channel::{RdpEventSender, event_channel};
mod input_queue;
use input_queue::input_channel;
pub(crate) use input_queue::{RdpInputHandle, RdpInputReceiver};

use super::connection::{ConnectionLinkConfig, ConnectionNodeId, RdpLinkConfig};
use super::rdp_certificate::{RdpCertificatePrompt, RdpCertificateVerifier};
use super::worker::{WorkerCancellation, WorkerGuard};

/// RDP 客户端声明的客户端构建号；仅用于填充连接协商字段。
const RDP_CLIENT_BUILD: u32 = 1;
/// IronRDP 参考客户端使用的客户端目录字段。
const RDP_CLIENT_DIR: &str = "C:\\Windows\\System32\\mstscax.dll";
/// RDP 客户端名称，保持简短以兼容 NetBIOS 名称限制。
const RDP_CLIENT_NAME: &str = "argus";
/// 连接阶段含 TCP、RDP 协商、TLS 和认证，避免服务器不响应时永久等待。
const RDP_CONNECT_TIMEOUT: Duration = Duration::from_secs(30);
const RDP_TCP_CONNECT_TIMEOUT: Duration = Duration::from_secs(10);
/// IronRDP 当前只提供非阻塞预留接口，背压时短暂让出执行权再尝试，保留同一条命令。
const RDP_INPUT_RETRY_INTERVAL: Duration = Duration::from_millis(5);
const RDP_CONTROL_DELIVERY_TIMEOUT: Duration = Duration::from_secs(5);
/// RDP 会话状态。
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) enum RdpSessionStatus {
    /// 正在建立连接。
    Connecting,
    /// 证书校验失败，等待用户明确批准后重新连接。
    AwaitingCertificate,
    /// 桌面已经激活，可以接收输入。
    Connected,
    /// 远端主动结束或客户端正常关闭。
    Disconnected,
    /// 连接协商或网络握手失败。
    Failed,
}

/// RDP 键盘修饰键快照。
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub(crate) struct RdpKeyModifiers {
    /// Control 键。
    pub control: bool,
    /// Alt/Option 键。
    pub alt: bool,
    /// Shift 键。
    pub shift: bool,
    /// Command/Windows/Super 键。
    pub platform: bool,
}

/// RDP 键鼠输入命令；由 UI 线程发送给 RDP worker。
#[derive(Clone, Debug)]
pub(crate) enum RdpInputCommand {
    /// 键盘按下。
    KeyDown {
        /// GPUI 按键名。
        key: String,
        /// 当前布局产生的字符。
        key_char: Option<String>,
        /// 按下时的修饰键状态。
        modifiers: RdpKeyModifiers,
    },
    /// 键盘释放。
    KeyUp {
        /// GPUI 按键名。
        key: String,
        /// 释放时的修饰键状态。
        modifiers: RdpKeyModifiers,
    },
    /// 鼠标移动到远端桌面坐标。
    MouseMove {
        /// 远端 X 坐标。
        x: u16,
        /// 远端 Y 坐标。
        y: u16,
        /// 当前修饰键状态。
        modifiers: RdpKeyModifiers,
    },
    /// 鼠标按钮状态变化。
    MouseButton {
        /// 发生变化的按钮。
        button: RdpMouseButton,
        /// 是否按下。
        is_pressed: bool,
        /// 远端 X 坐标。
        x: u16,
        /// 远端 Y 坐标。
        y: u16,
        /// 当前修饰键状态。
        modifiers: RdpKeyModifiers,
    },
    /// 滚轮滚动。
    Wheel {
        /// 远端 X 坐标。
        x: u16,
        /// 远端 Y 坐标。
        y: u16,
        /// 是否垂直滚动。
        is_vertical: bool,
        /// 滚动单位；正数表示向上或向右。
        rotation_units: i16,
        /// 当前修饰键状态。
        modifiers: RdpKeyModifiers,
    },
    /// 修饰键独立变化，覆盖 macOS 的 FlagsChanged 事件。
    ModifiersChanged {
        modifiers: RdpKeyModifiers,
        caps_lock: bool,
    },
    /// 释放所有已按下按键和鼠标按钮，避免切换标签后远端输入卡住。
    ReleaseAll,
    /// 关闭会话；由输入句柄析构时发送。
    Close,
}

/// RDP 鼠标按钮。
#[derive(Clone, Copy, Debug, Eq, Ord, PartialEq, PartialOrd)]
pub(crate) enum RdpMouseButton {
    /// 左键。
    Left,
    /// 右键。
    Right,
    /// 中键。
    Middle,
}

/// RDP worker 回传给 UI 的事件。
#[derive(Debug)]
pub(crate) enum RdpSessionEvent {
    /// 严格握手已结束，只展示公开证书信息，确认前不发送认证信息。
    CertificateRequired {
        session_id: usize,
        prompt: Box<RdpCertificatePrompt>,
    },
    /// 连接协商完成。
    Connected {
        /// 会话 ID。
        session_id: usize,
    },
    /// 完整桌面帧；像素为 BGRA 字节序。
    Frame {
        /// 会话 ID。
        session_id: usize,
        /// 帧宽度。
        width: u16,
        /// 帧高度。
        height: u16,
        /// BGRA 像素字节。
        bgra: Vec<u8>,
    },
    /// 连接或会话失败。
    Failed {
        /// 会话 ID。
        session_id: usize,
        /// 面向用户的错误原因。
        message: String,
    },
    /// 会话正常结束。
    Closed {
        /// 会话 ID。
        session_id: usize,
        /// 面向用户的结束原因。
        message: String,
    },
}

/// RDP 会话运行期状态，存放在 `ArgusApp` 中并由 UI 渲染。
pub(crate) struct RdpSessionState {
    /// 会话 ID，与标签页中的 `session_id` 对应。
    pub id: usize,
    /// 关联的链接节点 ID。
    pub link_id: ConnectionNodeId,
    /// 标签标题，沿用链接名称。
    pub title: String,
    /// 当前会话状态。
    pub status: RdpSessionStatus,
    /// 已失败握手的证书确认摘要；批准后创建新的工作会话。
    pub pending_certificate: Option<RdpCertificatePrompt>,
    /// 最近一帧桌面图像。
    pub image: Option<Arc<RenderImage>>,
    /// 最近一帧的原始尺寸，用于把鼠标位置换算为远端坐标。
    pub frame_size: Option<(u16, u16)>,
    /// 最近一次鼠标落在远端桌面内的坐标；鼠标移出视口后释放按钮时复用。
    pub last_pointer_position: Option<(u16, u16)>,
    /// 最近一次状态提示。
    pub message: Option<String>,
    /// 发送输入的句柄；断开后置空。
    pub input: Option<RdpInputHandle>,
    /// 后台 worker 生命周期守卫。
    pub worker_guard: Option<WorkerGuard>,
    /// 桌面视口句柄，用于读取渲染区域尺寸并换算鼠标坐标。
    pub viewport_scroll: ScrollHandle,
}

impl RdpSessionState {
    /// UI 回归测试复用生产构造逻辑，不启动网络 worker 或保存真实连接凭据。
    #[cfg(test)]
    pub(crate) fn for_test(id: usize, link: &ConnectionLinkConfig, input: RdpInputHandle) -> Self {
        let (guard, _) = WorkerGuard::new(id);
        let mut session = Self::connecting(id, link, input, guard);
        session.worker_guard = None;
        session.status = RdpSessionStatus::Connected;
        session
    }

    /// 创建一个处于“连接中”的 RDP 会话状态。
    pub(crate) fn connecting(
        id: usize,
        link: &ConnectionLinkConfig,
        input: RdpInputHandle,
        worker_guard: WorkerGuard,
    ) -> Self {
        Self {
            id,
            link_id: link.id,
            title: link.name.clone(),
            status: RdpSessionStatus::Connecting,
            pending_certificate: None,
            image: None,
            frame_size: None,
            last_pointer_position: None,
            message: Some("正在建立 RDP 连接...".to_string()),
            input: Some(input),
            worker_guard: Some(worker_guard),
            viewport_scroll: ScrollHandle::new(),
        }
    }

    /// 把 worker 回传的 BGRA 帧转换为 GPUI 可直接渲染的图像。
    ///
    /// 返回值：尺寸与像素数量一致时返回 `true`；损坏帧会被丢弃并保留上一帧。
    pub(crate) fn apply_frame(&mut self, width: u16, height: u16, bgra: Vec<u8>) -> bool {
        let Some(image) = image::RgbaImage::from_raw(u32::from(width), u32::from(height), bgra)
        else {
            return false;
        };
        self.image = Some(Arc::new(RenderImage::new(vec![image::Frame::new(image)])));
        self.frame_size = Some((width, height));
        true
    }
}

/// 启动 RDP worker，输入有界、帧仅保留最新值，关闭信号与普通输入独立。
pub(crate) fn spawn_rdp_worker(
    session_id: usize,
    rdp: RdpLinkConfig,
) -> Result<(RdpInputHandle, RdpEventReceiver, WorkerGuard)> {
    spawn_rdp_worker_with_timeout(session_id, rdp, RDP_CONNECT_TIMEOUT)
}

fn spawn_rdp_worker_with_timeout(
    session_id: usize,
    rdp: RdpLinkConfig,
    connect_timeout: Duration,
) -> Result<(RdpInputHandle, RdpEventReceiver, WorkerGuard)> {
    let verifier = RdpCertificateVerifier::new(&rdp)?;
    let config = build_rdp_config(&rdp, &verifier)?;
    let (output_sender, output_receiver) = output_channel(32);
    let client = RdpClient::new(config, output_sender);
    let input_sender = client.input_sender();
    let (input, commands) = input_channel();
    let (events, receiver) = event_channel();
    let (guard, cancellation) = WorkerGuard::new(session_id);
    thread::spawn(move || {
        run_rdp_worker(RdpWorker {
            session_id,
            client,
            input_sender,
            commands,
            output_receiver,
            events,
            cancellation,
            verifier,
            connect_timeout,
        });
    });
    Ok((input, receiver, guard))
}

/// 构造 IronRDP 客户端配置。
fn build_rdp_config(
    rdp: &RdpLinkConfig,
    verifier: &RdpCertificateVerifier,
) -> Result<ironrdp::client::config::Config> {
    let width = rdp
        .desktop_width
        .unwrap_or(crate::remote::connection::DEFAULT_RDP_DESKTOP_WIDTH);
    let height = rdp
        .desktop_height
        .unwrap_or(crate::remote::connection::DEFAULT_RDP_DESKTOP_HEIGHT);
    let mut builder = ConfigBuilder::new()
        .with_certificate_validation_callback(verifier.callback())
        .with_tcp_connect_attempt_timeout(RDP_TCP_CONNECT_TIMEOUT)
        .with_destination(Destination::from_parts(verifier.host(), rdp.port))
        .with_username(rdp.username.clone())
        .with_password(rdp.password.clone())
        .with_client_build(RDP_CLIENT_BUILD)
        .with_client_dir(RDP_CLIENT_DIR)
        .with_client_name(RDP_CLIENT_NAME)
        .with_platform(current_rdp_platform())
        .with_desktop_width(width)
        .with_desktop_height(height)
        // 服务端绘制光标，避免额外实现 PointerBitmap 的本地合成。
        .with_server_pointer(false);
    if let Some(domain) = rdp
        .domain
        .as_deref()
        .map(str::trim)
        .filter(|domain| !domain.is_empty())
    {
        builder = builder.with_domain(domain);
    }
    // 提供验证回调后 IronRDP 使用严格校验；回调只捕获证书挑战，不在握手线程等待用户。
    builder.build().context("RDP 配置无效")
}

/// 返回当前平台对应的 RDP 客户端平台标识。
fn current_rdp_platform() -> MajorPlatformType {
    if cfg!(target_os = "windows") {
        MajorPlatformType::WINDOWS
    } else if cfg!(target_os = "macos") {
        MajorPlatformType::MACINTOSH
    } else if cfg!(target_os = "linux") {
        MajorPlatformType::UNIX
    } else {
        MajorPlatformType::UNSPECIFIED
    }
}

/// worker 的不可变依赖，便于隔离连接超时与通道背压测试。
struct RdpWorker {
    session_id: usize,
    client: RdpClient,
    input_sender: RdpInputSender,
    commands: RdpInputReceiver,
    output_receiver: ironrdp::client::output_channel::OutputEventReceiver,
    events: RdpEventSender,
    cancellation: WorkerCancellation,
    verifier: RdpCertificateVerifier,
    connect_timeout: Duration,
}

/// 在单线程运行时同时推进网络、输入、输出和取消，任何 UI 背压都不能阻塞该线程。
fn run_rdp_worker(worker: RdpWorker) {
    let runtime = match tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
    {
        Ok(runtime) => runtime,
        Err(error) => {
            let failure = RdpSessionEvent::Failed {
                session_id: worker.session_id,
                message: format!("无法创建 RDP 异步运行时：{error}"),
            };
            if worker.events.control_sender().try_send(failure).is_err() {
                eprintln!(
                    "RDP 会话启动失败且界面已关闭，会话 ID={}",
                    worker.session_id
                );
            }
            return;
        }
    };
    runtime.block_on(run_rdp_worker_async(worker));
}

async fn run_rdp_worker_async(worker: RdpWorker) {
    let RdpWorker {
        session_id,
        client,
        input_sender,
        commands,
        mut output_receiver,
        events,
        cancellation,
        verifier,
        connect_timeout,
    } = worker;
    let mut run_future = std::pin::pin!(client.run());
    let mut run_finished = false;
    let mut state = RdpInputState::default();
    let mut pending_command = None;
    let mut connected = false;
    let mut deadline = tokio::time::Instant::now() + connect_timeout;
    let terminal = loop {
        match commands.ensure_open() {
            Ok(true) => {}
            Ok(false) => break None,
            Err(error) => {
                break Some(RdpSessionEvent::Failed {
                    session_id,
                    message: error.to_string(),
                });
            }
        }
        if let Err(error) = flush_pending_input(&mut pending_command, &mut state, &input_sender) {
            break Some(RdpSessionEvent::Failed {
                session_id,
                message: error.to_string(),
            });
        }
        tokio::select! {
            _ = cancellation.cancelled() => break None,
            _ = tokio::time::sleep_until(deadline), if !connected => {
                break Some(RdpSessionEvent::Failed { session_id, message: "RDP 连接超时，服务器未在限定时间内完成协商和认证".into() });
            }
            _ = run_future.as_mut(), if !run_finished => { run_finished = true; }
            _ = tokio::time::sleep(RDP_INPUT_RETRY_INTERVAL), if pending_command.is_some() => {}
            command = commands.recv(), if pending_command.is_none() => {
                match command {
                    Ok(Some(RdpInputCommand::Close)) | Ok(None) => break None,
                    Ok(Some(command)) if connected => pending_command = Some(command),
                    Ok(Some(_)) => {}
                    Err(error) => break Some(RdpSessionEvent::Failed { session_id, message: error.to_string() }),
                }
            }
            event = output_receiver.recv() => {
                match event {
                    Some(RdpOutputEvent::ServerRedirected { .. }) => {
                        // 重定向也是新建连接，不能沿用已连接标记绕过总握手截止时间。
                        connected = false;
                        deadline = tokio::time::Instant::now() + connect_timeout;
                        pending_command = None;
                        state = RdpInputState::default();
                    }
                    Some(RdpOutputEvent::Connected) => {
                        if !connected {
                            connected = true;
                            if !send_control_event(&events, RdpSessionEvent::Connected { session_id }, &cancellation).await { break None; }
                        }
                    }
                    Some(RdpOutputEvent::Image { buffer, width, height }) => {
                        let (width, height) = (width.get(), height.get());
                        let Some(bgra) = frame_to_bgra(&buffer, width, height) else {
                            break Some(RdpSessionEvent::Failed { session_id, message: "RDP 返回的桌面帧尺寸无效，已断开连接".into() });
                        };
                        match events.send_frame(RdpSessionEvent::Frame { session_id, width, height, bgra }) {
                            Ok(true) => {}
                            Ok(false) => break None,
                            Err(error) => break Some(RdpSessionEvent::Failed { session_id, message: error.to_string() }),
                        }
                    }
                    Some(RdpOutputEvent::ConnectionFailure(error)) => {
                        break Some(certificate_or_failure(session_id, &verifier, format!("RDP 连接失败：{}", error.report())));
                    }
                    Some(RdpOutputEvent::Terminated(Err(error))) => {
                        break Some(certificate_or_failure(session_id, &verifier, format!("RDP 会话异常结束：{}", error.report())));
                    }
                    Some(RdpOutputEvent::Terminated(Ok(_))) | None => {
                        break Some(RdpSessionEvent::Closed { session_id, message: "RDP 会话已结束".into() });
                    }
                    Some(_) => {}
                }
            }
        }
    };
    input_sender.request_close();
    if let Some(event) = terminal {
        send_control_event(&events, event, &cancellation).await;
    }
}

/// 证书失败单独展示确认状态，不能再以普通失败事件覆盖待确认弹窗。
fn certificate_or_failure(
    session_id: usize,
    verifier: &RdpCertificateVerifier,
    message: String,
) -> RdpSessionEvent {
    match verifier.take_pending() {
        Some(prompt) => RdpSessionEvent::CertificateRequired {
            session_id,
            prompt: Box::new(prompt),
        },
        None => RdpSessionEvent::Failed {
            session_id,
            message,
        },
    }
}

/// 正常输入背压保留原命令；取得容量后才推进本地按键状态并提交整批事件。
fn flush_pending_input(
    pending: &mut Option<RdpInputCommand>,
    state: &mut RdpInputState,
    input: &RdpInputSender,
) -> Result<()> {
    if pending.is_none() {
        return Ok(());
    }
    match input.try_reserve() {
        Ok(permit) => {
            let command = pending.take().expect("已确认存在待发送命令");
            let events = state.encode(command);
            if !events.is_empty() {
                permit.send(RdpInputEvent::FastPath(events));
            }
            Ok(())
        }
        Err(mpsc::error::TrySendError::Full(())) => Ok(()),
        Err(mpsc::error::TrySendError::Closed(())) => anyhow::bail!("RDP 输入通道已关闭"),
    }
}

/// 控制事件可取消且有截止时间；帧不经过此通道，不会因 UI 缓慢阻塞网络。
async fn send_control_event(
    events: &RdpEventSender,
    event: RdpSessionEvent,
    cancellation: &WorkerCancellation,
) -> bool {
    let session_id = match &event {
        RdpSessionEvent::Connected { session_id }
        | RdpSessionEvent::Frame { session_id, .. }
        | RdpSessionEvent::Failed { session_id, .. }
        | RdpSessionEvent::Closed { session_id, .. }
        | RdpSessionEvent::CertificateRequired { session_id, .. } => *session_id,
    };
    tokio::select! {
        _ = cancellation.cancelled() => false,
        result = tokio::time::timeout(RDP_CONTROL_DELIVERY_TIMEOUT, events.send(event)) => match result {
            Ok(Ok(())) => true,
            Ok(Err(_)) => false,
            Err(_) => {
                eprintln!("RDP 控制事件发送超时，会话 ID={session_id}");
                false
            }
        }
    }
}

/// 把 IronRDP 的 `0x00RRGGBB` 帧转换为 GPUI 需要的 BGRA 字节。
fn frame_to_bgra(buffer: &[u32], width: u16, height: u16) -> Option<Vec<u8>> {
    let expected_len = usize::from(width)
        .checked_mul(usize::from(height))
        .filter(|pixel_count| *pixel_count == buffer.len())?;
    let mut bgra = Vec::with_capacity(expected_len.checked_mul(4)?);
    for pixel in buffer {
        bgra.push((*pixel & 0xFF) as u8);
        bgra.push(((*pixel >> 8) & 0xFF) as u8);
        bgra.push(((*pixel >> 16) & 0xFF) as u8);
        bgra.push(0xFF);
    }
    Some(bgra)
}

/// 输入状态只在取得下游队列容量后推进；释放事件不会因正常背压而丢失。
#[derive(Default)]
struct RdpInputState {
    pressed_keys: HashMap<String, PressedKey>,
    modifiers: RdpKeyModifiers,
    pressed_buttons: std::collections::BTreeSet<RdpMouseButton>,
    pointer_position: (u16, u16),
    caps_lock: bool,
}

/// 已按下按键的编码方式，释放时复用按下时的编码。
#[derive(Clone)]
enum PressedKey {
    Scancode(Scancode),
    Unicode(Vec<u16>),
}

impl RdpInputState {
    /// 把一条有序命令编码为原子输入批次；调用方先取得 IronRDP 队列许可。
    fn encode(&mut self, command: RdpInputCommand) -> SmallVec<[FastPathInputEvent; 2]> {
        let mut events = SmallVec::new();
        match command {
            RdpInputCommand::KeyDown {
                key,
                key_char,
                modifiers,
            } => {
                self.sync_modifiers(modifiers, &mut events);
                if !is_modifier_key(&key)
                    && let Some(pressed) = key_press_for(&key, key_char.as_deref(), modifiers)
                {
                    Self::push_key_events(&pressed, false, &mut events);
                    self.pressed_keys.insert(key.to_lowercase(), pressed);
                }
            }
            RdpInputCommand::KeyUp { key, modifiers } => {
                if let Some(pressed) = self.pressed_keys.remove(&key.to_lowercase()) {
                    Self::push_key_events(&pressed, true, &mut events);
                }
                self.sync_modifiers(modifiers, &mut events);
            }
            RdpInputCommand::ModifiersChanged {
                modifiers,
                caps_lock,
            } => {
                self.sync_modifiers(modifiers, &mut events);
                if self.caps_lock != caps_lock {
                    self.caps_lock = caps_lock;
                    events.push(FastPathInputEvent::SyncEvent(if caps_lock {
                        SynchronizeFlags::CAPS_LOCK
                    } else {
                        SynchronizeFlags::empty()
                    }));
                }
            }
            RdpInputCommand::MouseMove { x, y, modifiers } => {
                self.sync_modifiers(modifiers, &mut events);
                self.pointer_position = (x, y);
                events.push(mouse_event(PointerFlags::MOVE, 0, x, y));
            }
            RdpInputCommand::MouseButton {
                button,
                is_pressed,
                x,
                y,
                modifiers,
            } => {
                self.sync_modifiers(modifiers, &mut events);
                self.pointer_position = (x, y);
                let mut flags = button.pointer_flags();
                if is_pressed {
                    flags |= PointerFlags::DOWN;
                    self.pressed_buttons.insert(button);
                } else {
                    self.pressed_buttons.remove(&button);
                }
                events.push(mouse_event(flags, 0, x, y));
            }
            RdpInputCommand::Wheel {
                x,
                y,
                is_vertical,
                rotation_units,
                modifiers,
            } => {
                self.sync_modifiers(modifiers, &mut events);
                self.pointer_position = (x, y);
                let flags = if is_vertical {
                    PointerFlags::VERTICAL_WHEEL
                } else {
                    PointerFlags::HORIZONTAL_WHEEL
                };
                // IronRDP 按九位补码编码有符号滚动值，不能先取绝对值再手工设置负号。
                events.push(mouse_event(flags, rotation_units.clamp(-256, 255), x, y));
            }
            RdpInputCommand::ReleaseAll => {
                for pressed in self.pressed_keys.values() {
                    Self::push_key_events(pressed, true, &mut events);
                }
                self.pressed_keys.clear();
                for button in &self.pressed_buttons {
                    events.push(mouse_event(
                        button.pointer_flags(),
                        0,
                        self.pointer_position.0,
                        self.pointer_position.1,
                    ));
                }
                self.pressed_buttons.clear();
                self.sync_modifiers(RdpKeyModifiers::default(), &mut events);
            }
            RdpInputCommand::Close => {}
        }
        events
    }

    fn push_key_events(
        pressed: &PressedKey,
        release: bool,
        events: &mut SmallVec<[FastPathInputEvent; 2]>,
    ) {
        let flags = if release {
            KeyboardFlags::RELEASE
        } else {
            KeyboardFlags::empty()
        };
        match pressed {
            PressedKey::Scancode(scancode) => events.push(keyboard_event(flags, *scancode)),
            PressedKey::Unicode(units) => events.extend(
                units
                    .iter()
                    .map(|unit| FastPathInputEvent::UnicodeKeyboardEvent(flags, *unit)),
            ),
        }
    }

    /// 先释放旧修饰键，再按下新修饰键，保持平台修饰键事件与普通按键一致。
    fn sync_modifiers(
        &mut self,
        desired: RdpKeyModifiers,
        events: &mut SmallVec<[FastPathInputEvent; 2]>,
    ) {
        let modifiers = [
            (
                self.modifiers.control,
                desired.control,
                Scancode::from_u8(false, 0x1D),
            ),
            (
                self.modifiers.alt,
                desired.alt,
                Scancode::from_u8(false, 0x38),
            ),
            (
                self.modifiers.shift,
                desired.shift,
                Scancode::from_u8(false, 0x2A),
            ),
            (
                self.modifiers.platform,
                desired.platform,
                Scancode::from_u8(true, 0x5B),
            ),
        ];
        for (was_pressed, should_press, scancode) in modifiers {
            if was_pressed && !should_press {
                events.push(keyboard_event(KeyboardFlags::RELEASE, scancode));
            }
        }
        for (was_pressed, should_press, scancode) in modifiers {
            if !was_pressed && should_press {
                events.push(keyboard_event(KeyboardFlags::empty(), scancode));
            }
        }
        self.modifiers = desired;
    }
}

impl RdpMouseButton {
    /// 返回按钮对应的 RDP PointerFlags。
    fn pointer_flags(self) -> PointerFlags {
        match self {
            Self::Left => PointerFlags::LEFT_BUTTON,
            Self::Right => PointerFlags::RIGHT_BUTTON,
            Self::Middle => PointerFlags::MIDDLE_BUTTON_OR_WHEEL,
        }
    }
}

/// 判断 GPUI 按键名是否代表修饰键本身。
fn is_modifier_key(key: &str) -> bool {
    matches!(
        key.to_ascii_lowercase().as_str(),
        "shift"
            | "control"
            | "ctrl"
            | "alt"
            | "option"
            | "platform"
            | "cmd"
            | "command"
            | "super"
            | "win"
            | "meta"
            | "fn"
    )
}

/// 为一次键盘按下选择扫描码或 Unicode 编码。
fn key_press_for(
    key: &str,
    key_char: Option<&str>,
    modifiers: RdpKeyModifiers,
) -> Option<PressedKey> {
    let is_plain_key = key.chars().count() == 1;
    if is_plain_key
        && !modifiers.control
        && !modifiers.platform
        && let Some(text) = key_char.filter(|text| !text.is_empty())
    {
        let units = text.encode_utf16().collect::<Vec<_>>();
        let is_printable = text.chars().all(|ch| !ch.is_control());
        // Option 在 macOS 上用于输入特殊字符；只有字符确实变化时才按文本发送，
        // 否则保留 Alt 快捷键语义。
        let is_alt_text = !modifiers.alt || text != key;
        if is_printable && is_alt_text {
            return Some(PressedKey::Unicode(units));
        }
    }
    rdp_scancode_for_key(key).map(PressedKey::Scancode)
}

/// 把 GPUI 按键名映射为 RDP 扫描码。
fn rdp_scancode_for_key(key: &str) -> Option<Scancode> {
    let normalized = key.to_ascii_lowercase();
    let scancode = match normalized.as_str() {
        "escape" => Scancode::from_u8(false, 0x01),
        "backspace" => Scancode::from_u8(false, 0x0E),
        "tab" => Scancode::from_u8(false, 0x0F),
        "enter" | "return" => Scancode::from_u8(false, 0x1C),
        "space" => Scancode::from_u8(false, 0x39),
        "capslock" | "caps_lock" => Scancode::from_u8(false, 0x3A),
        "numlock" | "num_lock" => Scancode::from_u8(false, 0x45),
        "scrolllock" | "scroll_lock" => Scancode::from_u8(false, 0x46),
        "printscreen" | "print_screen" => Scancode::from_u8(true, 0x37),
        "pause" => Scancode::from_u8(false, 0x1D),
        "insert" => Scancode::from_u8(true, 0x52),
        "delete" => Scancode::from_u8(true, 0x53),
        "home" => Scancode::from_u8(true, 0x47),
        "end" => Scancode::from_u8(true, 0x4F),
        "pageup" | "page_up" => Scancode::from_u8(true, 0x49),
        "pagedown" | "page_down" => Scancode::from_u8(true, 0x51),
        "up" => Scancode::from_u8(true, 0x48),
        "down" => Scancode::from_u8(true, 0x50),
        "left" => Scancode::from_u8(true, 0x4B),
        "right" => Scancode::from_u8(true, 0x4D),
        "menu" | "contextmenu" | "context_menu" => Scancode::from_u8(true, 0x5D),
        "f1" => Scancode::from_u8(false, 0x3B),
        "f2" => Scancode::from_u8(false, 0x3C),
        "f3" => Scancode::from_u8(false, 0x3D),
        "f4" => Scancode::from_u8(false, 0x3E),
        "f5" => Scancode::from_u8(false, 0x3F),
        "f6" => Scancode::from_u8(false, 0x40),
        "f7" => Scancode::from_u8(false, 0x41),
        "f8" => Scancode::from_u8(false, 0x42),
        "f9" => Scancode::from_u8(false, 0x43),
        "f10" => Scancode::from_u8(false, 0x44),
        "f11" => Scancode::from_u8(false, 0x57),
        "f12" => Scancode::from_u8(false, 0x58),
        "f13" => Scancode::from_u8(false, 0x64),
        "f14" => Scancode::from_u8(false, 0x65),
        "f15" => Scancode::from_u8(false, 0x66),
        "f16" => Scancode::from_u8(false, 0x67),
        "f17" => Scancode::from_u8(false, 0x68),
        "f18" => Scancode::from_u8(false, 0x69),
        "f19" => Scancode::from_u8(false, 0x6A),
        "f20" => Scancode::from_u8(false, 0x6B),
        "f21" => Scancode::from_u8(false, 0x6C),
        "f22" => Scancode::from_u8(false, 0x6D),
        "f23" => Scancode::from_u8(false, 0x6E),
        "f24" => Scancode::from_u8(false, 0x6F),
        "-" | "minus" => Scancode::from_u8(false, 0x0C),
        "=" | "equal" | "plus" => Scancode::from_u8(false, 0x0D),
        "[" | "bracketleft" | "leftbracket" => Scancode::from_u8(false, 0x1A),
        "]" | "bracketright" | "rightbracket" => Scancode::from_u8(false, 0x1B),
        ";" | "semicolon" => Scancode::from_u8(false, 0x27),
        "'" | "quote" | "apostrophe" => Scancode::from_u8(false, 0x28),
        "`" | "grave" | "backquote" => Scancode::from_u8(false, 0x29),
        "\\" | "backslash" => Scancode::from_u8(false, 0x2B),
        "," | "comma" => Scancode::from_u8(false, 0x33),
        "." | "period" => Scancode::from_u8(false, 0x34),
        "/" | "slash" => Scancode::from_u8(false, 0x35),
        "a" => Scancode::from_u8(false, 0x1E),
        "b" => Scancode::from_u8(false, 0x30),
        "c" => Scancode::from_u8(false, 0x2E),
        "d" => Scancode::from_u8(false, 0x20),
        "e" => Scancode::from_u8(false, 0x12),
        "f" => Scancode::from_u8(false, 0x21),
        "g" => Scancode::from_u8(false, 0x22),
        "h" => Scancode::from_u8(false, 0x23),
        "i" => Scancode::from_u8(false, 0x17),
        "j" => Scancode::from_u8(false, 0x24),
        "k" => Scancode::from_u8(false, 0x25),
        "l" => Scancode::from_u8(false, 0x26),
        "m" => Scancode::from_u8(false, 0x32),
        "n" => Scancode::from_u8(false, 0x31),
        "o" => Scancode::from_u8(false, 0x18),
        "p" => Scancode::from_u8(false, 0x19),
        "q" => Scancode::from_u8(false, 0x10),
        "r" => Scancode::from_u8(false, 0x13),
        "s" => Scancode::from_u8(false, 0x1F),
        "t" => Scancode::from_u8(false, 0x14),
        "u" => Scancode::from_u8(false, 0x16),
        "v" => Scancode::from_u8(false, 0x2F),
        "w" => Scancode::from_u8(false, 0x11),
        "x" => Scancode::from_u8(false, 0x2D),
        "y" => Scancode::from_u8(false, 0x15),
        "z" => Scancode::from_u8(false, 0x2C),
        "0" => Scancode::from_u8(false, 0x0B),
        "1" => Scancode::from_u8(false, 0x02),
        "2" => Scancode::from_u8(false, 0x03),
        "3" => Scancode::from_u8(false, 0x04),
        "4" => Scancode::from_u8(false, 0x05),
        "5" => Scancode::from_u8(false, 0x06),
        "6" => Scancode::from_u8(false, 0x07),
        "7" => Scancode::from_u8(false, 0x08),
        "8" => Scancode::from_u8(false, 0x09),
        "9" => Scancode::from_u8(false, 0x0A),
        _ => return None,
    };
    Some(scancode)
}

/// 构造 FastPath 键盘事件，并补齐扩展键标志。
fn keyboard_event(flags: KeyboardFlags, scancode: Scancode) -> FastPathInputEvent {
    let (is_extended, code) = scancode.as_u8();
    let flags = if is_extended {
        flags | KeyboardFlags::EXTENDED
    } else {
        flags
    };
    FastPathInputEvent::KeyboardEvent(flags, code)
}

/// 构造 FastPath 鼠标事件。
fn mouse_event(flags: PointerFlags, wheel_units: i16, x: u16, y: u16) -> FastPathInputEvent {
    FastPathInputEvent::MouseEvent(MousePdu {
        flags,
        number_of_wheel_rotation_units: wheel_units,
        x_position: x,
        y_position: y,
    })
}

#[cfg(test)]
mod tests {
    use std::time::Duration;

    use super::*;

    /// 验证 worker 在目标端口关闭时通过事件通道返回连接失败。
    #[test]
    fn worker_reports_connection_failure_for_closed_port() {
        let listener = std::net::TcpListener::bind("127.0.0.1:0").expect("应能绑定测试端口");
        let port = listener.local_addr().expect("应能读取测试端口").port();
        drop(listener);

        let (input, receiver, _guard) = spawn_rdp_worker(
            1,
            RdpLinkConfig {
                host: "127.0.0.1".to_string(),
                port,
                username: "admin".to_string(),
                password: uuid::Uuid::new_v4().to_string(),
                ..RdpLinkConfig::default()
            },
        )
        .expect("应能启动 RDP worker");

        let (sender, event_receiver) = std::sync::mpsc::channel();
        std::thread::spawn(move || {
            let _ = sender.send(receiver.recv_blocking());
        });
        let event = event_receiver
            .recv_timeout(Duration::from_secs(5))
            .expect("RDP worker 应在超时前返回事件")
            .expect("事件通道不应关闭");
        assert!(matches!(
            event,
            RdpSessionEvent::Failed { session_id: 1, .. }
        ));
        drop(input);
    }

    /// 验证 BGRA 转换按 B、G、R、A 顺序输出，并拒绝尺寸不一致的帧。
    #[test]
    fn frame_conversion_uses_bgra_byte_order() {
        let bgra = frame_to_bgra(&[0x00112233, 0x00AABBCC], 2, 1).expect("帧尺寸应匹配");
        assert_eq!(bgra, vec![0x33, 0x22, 0x11, 0xFF, 0xCC, 0xBB, 0xAA, 0xFF]);
        assert!(frame_to_bgra(&[0x00112233], 2, 1).is_none());
    }

    /// 验证 RDP 配置填入必需字段并使用默认桌面尺寸。
    #[test]
    fn rdp_config_builds_with_required_client_identity() {
        let rdp = RdpLinkConfig {
            host: "127.0.0.1".to_string(),
            port: 3389,
            username: "admin".to_string(),
            password: uuid::Uuid::new_v4().to_string(),
            ..RdpLinkConfig::default()
        };
        let verifier = RdpCertificateVerifier::new(&rdp).unwrap();
        let config = build_rdp_config(&rdp, &verifier).expect("完整连接字段应能构造 IronRDP 配置");
        assert_eq!(config.destination().name(), "127.0.0.1");
        assert_eq!(config.destination().port(), 3389);
        assert_eq!(format!("{:?}", config.certificate_validation()), "Strict");
        assert!(config.certificate_validation_callback().is_some());
        assert_eq!(
            config.tcp_connect_attempt_timeout(),
            Some(RDP_TCP_CONNECT_TIMEOUT)
        );
    }

    /// 验证常用按键映射到标准扫描码，扩展键带扩展标志。
    #[test]
    fn scancode_mapping_covers_navigation_and_letters() {
        let (extended, code) = rdp_scancode_for_key("up").expect("方向键应映射").as_u8();
        assert!(extended);
        assert_eq!(code, 0x48);

        let (extended, code) = rdp_scancode_for_key("a").expect("字母键应映射").as_u8();
        assert!(!extended);
        assert_eq!(code, 0x1E);

        assert!(rdp_scancode_for_key("unknown-key").is_none());
    }

    /// 验证普通字符使用 Unicode 输入，而 Control 组合使用扫描码。
    #[test]
    fn key_encoding_prefers_unicode_only_for_plain_text() {
        assert!(matches!(
            key_press_for("a", Some("a"), RdpKeyModifiers::default()),
            Some(PressedKey::Unicode(units)) if units == vec![u16::from(b'a')]
        ));
        assert!(matches!(
            key_press_for(
                "c",
                Some("c"),
                RdpKeyModifiers {
                    control: true,
                    ..RdpKeyModifiers::default()
                }
            ),
            Some(PressedKey::Scancode(_))
        ));
    }
}

#[cfg(test)]
#[path = "rdp/worker_tests.rs"]
mod worker_tests;
