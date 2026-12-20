//! 鸿蒙专属 FFI 边界。DesignCraft（页面排版）与全部排版/文档处理逻辑保持在安全 Rust 上游
//! （`designcraft-ui-egui` + `designcraft-engine`）。
//!
//! 与 WordCraft 同构：DesignApp 已把宿主缝直接暴露为
//! `new(Session, Services)` / `logic(ctx)` / `raw_input_hook(ctx, raw)` / `ui(ui)` / `run(id, params)`，
//! 无需 patch 上游 ui-egui。
//!
//! 与 WordCraft 的关键差异：
//!   1) **文件服务接口**：DesignCraft 用 `Services { read, write, open_async, inbox, download, ... }`；
//!      WordCraft 用 `Services { pick_open, pick_save, download, host_save, ... }`。
//!   2) **打开文件**：走 `open_async` + `inbox` 通道（ArkTS 落沙箱后推 inbox），
//!      DesignCraft 官方浏览器路径，不经过 craft-dialogs。
//!   3) **保存**：DesignCraft 的 `file.save` 命令走引擎内部 `io::write_file`（`std::fs`），
//!      不经 `Services.write`。鸿蒙沙箱外不可直写，首版保存到沙箱内路径。
//!   4) **字体**：DesignApp::new 内部自动 `FontDb::global().scan_in_background()`，无需宿主
//!      手动装字体。界面 CJK 回退按字体**内部 family 名**匹配（"Noto Sans CJK SC" 等），故
//!      `locale.rs` 挂 `NotoSansCJK-Regular.ttc`（其 SC 面 family 命中候选），而非 family 名不在
//!      候选里的 `HarmonyOS_Sans_SC.ttf`（那会让界面中文全是方块）。
//!   5) **关窗保存**：DesignApp 自管「未保存更改」对话框（`handle_quit` 读
//!      `ctx.input(|i| i.viewport().close_requested())`：有未保存发 `CancelClose` 暂缓并弹
//!      Save/Don't Save/Cancel；用户确认后发 `Close`）。宿主只需把系统关窗注入为
//!      `ViewportEvent::Close`（下一帧），再据 DesignApp 发出的 `CancelClose`（保留窗口）/
//!      `Close`（放行）决定终止，无需读私有字段、也不做「没收到 CancelClose=无未保存」的反向推断。
#![allow(clippy::needless_lifetimes)]
mod appearance;
mod bridge;
mod display_color;
mod file_open;
mod form_factor;
mod input;
mod locale;
mod render;

use designcraft_ui_egui::{DesignApp, Services};
use std::{
    sync::{
        Arc, Mutex, OnceLock, mpsc,
        atomic::{AtomicI8, Ordering},
    },
    time::{Duration, Instant},
};

/// 把 `log` crate 的记录转到 hilog。
#[cfg(target_env = "ohos")]
mod glog {
    use std::ffi::{CString, c_char};

    unsafe extern "C" {
        fn wc_hilog(level: i32, message: *const c_char);
    }

    struct Hilog;

    impl log::Log for Hilog {
        fn enabled(&self, _: &log::Metadata<'_>) -> bool {
            true
        }

        fn log(&self, record: &log::Record<'_>) {
            let level = match record.level() {
                log::Level::Error => 2,
                log::Level::Warn => 1,
                _ => 0,
            };
            let line = format!("[{}] {}: {}", record.level(), record.target(), record.args());
            if let Ok(text) = CString::new(line) {
                unsafe { wc_hilog(level, text.as_ptr()) };
            }
        }

        fn flush(&self) {}
    }

    static LOGGER: Hilog = Hilog;

    pub fn install() {
        if log::set_logger(&LOGGER).is_ok() {
            log::set_max_level(log::LevelFilter::Info);
        }
    }
}

#[derive(serde::Deserialize)]
#[allow(dead_code)]
struct Config {
    files: String,
    #[serde(default)]
    documents: String,
    #[serde(default = "default_scale")]
    scale: f32,
    #[serde(default)]
    language: String,
    #[serde(default, rename = "systemLocale")]
    system_locale: String,
    #[serde(default, rename = "displayP3")]
    display_p3: bool,
    #[serde(default, rename = "systemTheme")]
    system_theme: String,
    #[serde(default)]
    fullscreen: bool,
    #[serde(default, rename = "deviceType")]
    device_type: String,
    #[serde(default, rename = "widthVp")]
    width_vp: f32,
}
fn default_scale() -> f32 {
    1.
}

#[allow(dead_code)]
enum Message {
    Attach(usize, u32, u32),
    Resize(u32, u32),
    Detach,
    Frame,
    Active(bool),
    Input(input::Input),
    Open(String, Vec<u8>),
    OpenPath(String, String),
    Drop(String, Vec<u8>, f32, f32),
    DropFile(String, std::fs::File, f32, f32),
    Close,
    Wake(Duration),
    Command(String, serde_json::Value),
}

static SEND: OnceLock<mpsc::Sender<Message>> = OnceLock::new();
fn send(message: Message) {
    if let Some(tx) = SEND.get() {
        let _ = tx.send(message);
    }
}

static SYSTEM_THEME_TOKEN: AtomicI8 = AtomicI8::new(0);

unsafe fn bytes<'a>(ptr: *const u8, len: usize) -> Option<&'a [u8]> {
    if len > isize::MAX as usize || (ptr.is_null() && len != 0) {
        return None;
    }
    if len == 0 {
        return Some(&[]);
    }
    Some(unsafe { std::slice::from_raw_parts(ptr, len) })
}

fn copy_bytes(data: &[u8]) -> Result<Vec<u8>, String> {
    let mut bytes = Vec::new();
    bytes
        .try_reserve_exact(data.len())
        .map_err(|e| format!("Not enough memory: {e}"))?;
    bytes.extend_from_slice(data);
    Ok(bytes)
}

fn write_temp_file(dir: &str, name: &str, bytes: &[u8]) -> std::io::Result<String> {
    let stamp = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_nanos())
        .unwrap_or(0);
    let safe: String = name
        .chars()
        .map(|c| if c.is_alphanumeric() || c == '.' || c == '-' || c == '_' { c } else { '_' })
        .collect();
    let path = std::path::Path::new(dir).join(format!("{stamp}_{safe}"));
    std::fs::write(&path, bytes)?;
    Ok(path.to_string_lossy().into_owned())
}

// ===================== FFI 导出 =====================

#[unsafe(no_mangle)]
pub unsafe extern "C" fn wc_init(ptr: *const u8, len: usize, notify: bridge::Notify) -> bool {
    let Some(data) = (unsafe { bytes(ptr, len) }) else { return false; };
    let Ok(config) = serde_json::from_slice::<Config>(data) else { return false; };
    if !config.scale.is_finite() || config.scale <= 0. || config.scale > 8. {
        return false;
    }
    bridge::init(notify);
    #[cfg(target_env = "ohos")]
    glog::install();
    locale::install(&config.files, &config.system_locale, &config.language);
    if !config.system_theme.is_empty() {
        let dark = config.system_theme.eq_ignore_ascii_case("dark");
        SYSTEM_THEME_TOKEN.store(if dark { 1 } else { -1 }, Ordering::Release);
        appearance::set_dark(dark);
    }
    let (tx, rx) = mpsc::channel();
    if SEND.set(tx).is_err() {
        return true;
    }
    std::thread::Builder::new()
        .name("designcraft-native".into())
        .spawn(move || {
            if std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| worker(config, rx))).is_err() {
                bridge::notify(0, "error", "Native host initialization failed", &[]);
            }
        })
        .is_ok()
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn wc_input(ptr: *const u8, len: usize) {
    let Some(data) = (unsafe { bytes(ptr, len) }) else { return; };
    let Ok(value) = serde_json::from_slice(data) else { return; };
    send(Message::Input(value));
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn wc_reply(
    id: u64, ok: bool,
    text: *const u8, text_len: usize,
    data: *const u8, len: usize,
) {
    let Some(text) = (unsafe { bytes(text, text_len) }) else {
        bridge::reply(id, Err("Invalid reply text buffer".into()));
        return;
    };
    let Some(data) = (unsafe { bytes(data, len) }) else {
        bridge::reply(id, Err("Invalid reply data buffer".into()));
        return;
    };
    let text = String::from_utf8_lossy(text).into_owned();
    bridge::reply(id, if ok { copy_bytes(data).map(|data| (text, data)) } else { Err(text) });
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn wc_open(text: *const u8, n: usize, data: *const u8, len: usize) {
    if let (Some(text), Some(data)) = (unsafe { bytes(text, n) }, unsafe { bytes(data, len) }) {
        match copy_bytes(data) {
            Ok(data) => send(Message::Open(String::from_utf8_lossy(text).into_owned(), data)),
            Err(error) => bridge::notify(0, "error", &error, &[]),
        }
    }
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn wc_drop(text: *const u8, n: usize, data: *const u8, len: usize, x: f32, y: f32) {
    if !x.is_finite() || !y.is_finite() { return; }
    if let (Some(text), Some(data)) = (unsafe { bytes(text, n) }, unsafe { bytes(data, len) }) {
        send(Message::Drop(String::from_utf8_lossy(text).into_owned(), data.to_vec(), x, y));
    }
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn wc_drop_file(text: *const u8, n: usize, fd: i32, x: f32, y: f32) {
    if !x.is_finite() || !y.is_finite() { return; }
    let Some(text) = (unsafe { bytes(text, n) }) else { return; };
    match unsafe { file_open::duplicate(fd) } {
        Ok(file) => send(Message::DropFile(String::from_utf8_lossy(text).into_owned(), file, x, y)),
        Err(error) => bridge::notify(0, "error", &error, &[]),
    }
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn wc_command(ptr: *const u8, len: usize) {
    let Some(data) = (unsafe { bytes(ptr, len) }) else { return; };
    let Ok(v) = serde_json::from_slice::<serde_json::Value>(data) else { return; };
    let Some(id) = v.get("id").and_then(|v| v.as_str()) else { return; };
    send(Message::Command(id.into(), v.get("params").cloned().unwrap_or_default()));
}

#[unsafe(no_mangle)]
pub unsafe extern "C" fn wc_attach(window: usize, w: u32, h: u32) {
    if window != 0 { send(Message::Attach(window, w, h)); }
}

#[unsafe(no_mangle)]
pub extern "C" fn wc_resize(w: u32, h: u32) { send(Message::Resize(w, h)); }

#[unsafe(no_mangle)]
pub extern "C" fn wc_detach() { bridge::cancel(); send(Message::Detach); }

#[unsafe(no_mangle)]
pub extern "C" fn wc_frame() { send(Message::Frame); }

#[unsafe(no_mangle)]
pub extern "C" fn wc_active(active: bool) { send(Message::Active(active)); }

#[unsafe(no_mangle)]
pub extern "C" fn wc_close() { send(Message::Close); }

// ===================== 仅 OHOS 宿主逻辑 =====================

#[cfg(target_env = "ohos")]
unsafe extern "C" {
    fn wc_request_vsync();
}

#[cfg(target_env = "ohos")]
fn worker(config: Config, rx: mpsc::Receiver<Message>) {
    bridge::notify(0, "stage", "Rust worker entered", &[]);
    let ctx = egui::Context::default();
    let form = form_factor::Form::new(&config.device_type, config.width_vp);
    bridge::notify(0, "diagnostic", &format!(
        "form factor {:?}, {:.0} vp, {:?}",
        form.device_type, form.width_vp, form.width_class
    ), &[]);

    let mut session = designcraft_engine::Session::default();
    session.recovery_dir = Some(std::path::PathBuf::from(config.files.clone()).join("recovery"));
    let services = services(&config.files);
    let mut app = DesignApp::new(session, services);
    // 界面语言：若宿主给了 zh，设为中文。
    if config.language.to_ascii_lowercase().starts_with("zh") {
        app.ui.language = "zh".to_string();
    }
    bridge::notify(0, "stage", "editor ready", &[]);

    let _ = ctx.run_logic(&egui::RawInput::default(), |ctx| app.logic(ctx));

    let mut render = match render::Render::new(config.display_p3) {
        Ok(render) => render,
        Err(error) => {
            bridge::notify(0, "error", &error, &[]);
            return;
        }
    };
    let mut active = true;
    let mut visible = false;
    let mut deadline: Option<Instant> = None;
    let started = Instant::now();
    let mut events: Vec<egui::Event> = Vec::new();
    let mut input_state = input::State::default();
    let mut close_pending = false;
    let mut terminating = false;
    let mut ime_shown = false;

    ctx.set_request_repaint_callback(|info| send(Message::Wake(info.delay)));
    bridge::notify(0, "ready", "Native host initialized", &[]);

    loop {
        let wait = deadline.map(|d| d.saturating_duration_since(Instant::now()));
        let message = match wait {
            Some(wait) => match rx.recv_timeout(wait) {
                Ok(m) => m,
                Err(mpsc::RecvTimeoutError::Timeout) => {
                    deadline = None;
                    if active && visible && render.attached() {
                        unsafe { wc_request_vsync() };
                    }
                    continue;
                }
                Err(_) => break,
            },
            None => match rx.recv() {
                Ok(m) => m,
                Err(_) => break,
            },
        };
        let result = std::panic::catch_unwind(std::panic::AssertUnwindSafe(
            || -> Result<(), String> {
                match message {
                    Message::Attach(ptr, w, h) => {
                        visible = w > 0 && h > 0;
                        render.bind(render::Window(ptr), w, h)?;
                        bridge::resume();
                        deadline = Some(Instant::now());
                        ime_shown = false;
                        bridge::notify(0, "ready", "Native egui / wgpu GLES", &[]);
                    }
                    Message::Resize(w, h) => {
                        visible = w > 0 && h > 0;
                        render.resize(w, h)?;
                        deadline = Some(Instant::now());
                    }
                    Message::Detach => {
                        visible = false;
                        deadline = None;
                        render.detach();
                        input_state.cancel(&mut events);
                        ime_shown = false;
                        bridge::notify(0, "ime", "hide", &[]);
                    }
                    Message::Active(value) => {
                        active = value;
                        if active {
                            bridge::resume();
                            deadline = Some(Instant::now());
                        } else {
                            deadline = None;
                            input_state.cancel(&mut events);
                        }
                    }
                    Message::Input(value) => {
                        if value.kind == "system_theme" {
                            let dark = value.text.eq_ignore_ascii_case("dark");
                            appearance::set_dark(dark);
                            deadline = Some(Instant::now());
                            return Ok(());
                        }
                        input_state.push(value, config.scale, &mut events);
                        deadline = Some(Instant::now());
                    }
                    Message::Open(name, data) => {
                        if let Ok(path) = write_temp_file(&config.files, &name, &data) {
                            open_into_app(&mut app, &path);
                        }
                        deadline = Some(Instant::now());
                    }
                    Message::OpenPath(purpose, path) => {
                        // 文件已被 ArkTS 复制进沙箱（.inbox），直接按路径载入：
                        // purpose=place → file.place（放置到光标），其余 → file.open（打开文档）。
                        let command = if purpose == "place" { "file.place" } else { "file.open" };
                        let result = app.run(command, serde_json::json!({ "path": path }));
                        log::info!("[dc] open into app ({purpose}) -> {result:?}");
                        deadline = Some(Instant::now());
                    }
                    Message::Drop(name, data, _x, _y) => {
                        if let Ok(path) = write_temp_file(&config.files, &name, &data) {
                            open_into_app(&mut app, &path);
                        }
                        deadline = Some(Instant::now());
                    }
                    Message::DropFile(name, file, _x, _y) => {
                        match file_open::read(file) {
                            Ok(data) => {
                                if let Ok(path) = write_temp_file(&config.files, &name, &data) {
                                    open_into_app(&mut app, &path);
                                }
                            }
                            Err(e) => bridge::notify(0, "error", &e, &[]),
                        }
                        deadline = Some(Instant::now());
                    }
                    Message::Close => {
                        // 关窗校验期间强制出帧：系统 X 可能先把窗口置后台（active=false），
                        // 若 Frame 分支因 !active 提前返回，DesignApp 的「未保存更改」框就画不出来。
                        active = true;
                        bridge::resume();
                        close_pending = true;
                        deadline = Some(Instant::now());
                    }
                    Message::Wake(delay) => {
                        if active && visible {
                            if let Some(next) = Instant::now().checked_add(delay) {
                                deadline = Some(deadline.map_or(next, |d| d.min(next)));
                            }
                        }
                    }
                    Message::Command(id, params) => {
                        let result = app.run(&id, params);
                        bridge::notify(0, "command", &format!("{id}: {result:?}"), &[]);
                        deadline = Some(Instant::now());
                    }
                    Message::Frame => {
                        if !visible { return Ok(()); }
                        // 关窗校验帧放行：即使窗口已失焦（active=false），有 pending 关闭也要出帧
                        // 让 DesignApp 弹出「未保存更改」框（§15.1：关窗期间强制出帧）。
                        if !active && !close_pending { return Ok(()); }
                        if !render.attached() { return Ok(()); }
                        let size = egui::vec2(
                            render.width as f32 / config.scale,
                            render.height as f32 / config.scale,
                        );
                        let mut raw = egui::RawInput {
                            screen_rect: Some(egui::Rect::from_min_size(egui::Pos2::ZERO, size)),
                            time: Some(started.elapsed().as_secs_f64()),
                            events: std::mem::take(&mut events),
                            system_theme: appearance::current(),
                            ..Default::default()
                        };
                        let viewport = raw.viewports.entry(egui::ViewportId::ROOT).or_default();
                        viewport.native_pixels_per_point = Some(config.scale);
                        viewport.inner_rect = raw.screen_rect;
                        viewport.focused = Some(true);
                        // 系统关窗 → 本帧注入 viewport.close_requested，让 DesignApp 的 handle_quit
                        // 走「未保存更改」分支：有未保存发 CancelClose 暂缓弹框、无则放行关闭。
                        if close_pending {
                            viewport.events.push(egui::ViewportEvent::Close);
                        }

                        app.raw_input_hook(&ctx, &mut raw);
                        let output = editor_frame(&ctx, &mut app, raw);
                        for command in &output.platform_output.commands {
                            if let egui::OutputCommand::OpenUrl(url) = command {
                                bridge::notify(0, "url", &url.url, &[]);
                            }
                        }
                        let ime_wanted = output.platform_output.ime.is_some();
                        if ime_wanted != ime_shown {
                            ime_shown = ime_wanted;
                            bridge::notify(0, "ime", if ime_wanted { "show" } else { "hide" }, &[]);
                        }
                        let mut commands = Vec::new();
                        let mut repaint_delay: Option<Duration> = None;
                        if let Some(v) = output.viewport_output.get(&egui::ViewportId::ROOT) {
                            commands.extend(v.commands.clone());
                            repaint_delay = Some(v.repaint_delay);
                        }
                        // 关窗判定（DesignApp 自管保存对话框，宿主只按它明确发出的命令裁决）：
                        //   - 发 `Close`（无未保存 / 用户在框里已确认 Save·Don't Save）→ 放行终止；
                        //   - 发 `CancelClose`（有未保存、正在弹「是否保存」）→ 保留窗口，等作答；
                        //     作答后 DesignApp 会再发 `Close` 走上条分支；
                        //   - 本帧注入了 close_requested 却既无 CancelClose 也无 Close（干净关闭）
                        //     → egui 语义即「放行」，通知宿主终止。
                        // 绝不把「本帧没有 CancelClose」当作「无未保存」直接放行：那样会在用户点
                        // X、框还没弹/未作答时误关（§15.1 头号根因）。
                        if !terminating {
                            let cancel = commands.contains(&egui::ViewportCommand::CancelClose);
                            let close_cmd = commands.contains(&egui::ViewportCommand::Close);
                            if close_cmd {
                                close_pending = false;
                                bridge::notify(0, "close", "", &[]);
                                terminating = true;
                            } else if close_pending && !cancel {
                                close_pending = false;
                                bridge::notify(0, "close", "", &[]);
                                terminating = true;
                            } else {
                                // CancelClose（弹保存框）：消费本帧注入的关闭意图、保留窗口继续等作答。
                                if cancel {
                                    close_pending = false;
                                }
                            }
                        }
                        let painted = render.paint(&ctx, output)?;
                        if first_frame_marker(painted) {
                            bridge::notify(0, "first_frame", "Native UI presented", &[]);
                        }
                        if painted && active && visible && render.attached() {
                            deadline = match repaint_delay {
                                Some(delay) if delay.is_zero() => Some(Instant::now()),
                                Some(delay) if delay < Duration::from_secs(3600) => {
                                    Some(Instant::now() + delay)
                                }
                                _ => None,
                            };
                        }
                    }
                }
                Ok(())
            },
        ));
        let _ = result;
    }
}

#[cfg(target_env = "ohos")]
#[allow(dead_code)]
fn first_frame_marker(painted: bool) -> bool {
    use std::sync::atomic::{AtomicBool, Ordering};
    static FIRST: AtomicBool = AtomicBool::new(false);
    if painted && !FIRST.swap(true, Ordering::AcqRel) {
        true
    } else {
        false
    }
}

#[cfg(target_env = "ohos")]
fn editor_frame(ctx: &egui::Context, app: &mut DesignApp, raw: egui::RawInput) -> egui::FullOutput {
    ctx.run_ui(raw, |ui| {
        if ui.ctx().current_pass_index() == 0 {
            app.logic(ui.ctx());
        }
        app.ui(ui);
    })
}

/// 构造 Services：
/// - read / write：沙箱内 std::fs 直接可用。
/// - open_async + inbox：打开文件走此通道（ArkTS 落沙箱后推 inbox）。
/// - download：设 Some 让 ask_save 直接 then(name)，避免 craft-dialogs 的 Unavailable 报错。
#[cfg(target_env = "ohos")]
fn services(_files: &str) -> Services {
    // v0.23.0：files 目录参数当前无消费方（recovery_dir 在调用侧 line 300 已单独设置，
    // 打开/保存均走 ArkTS 选择器通道）；保留参数位以对齐未来上游可能的沙箱路径需求。
    let inbox = Arc::new(Mutex::new(Vec::new()));
    Services {
        read: Some(Box::new(|p: &str| std::fs::read(p).map_err(|e| e.to_string()))),
        write: Some(Box::new(move |path: &str, bytes: &[u8]| {
            // 绝对（沙箱）路径直接写（如打开文件后的 .inbox 路径、导出到沙箱目录）；
            // 否则（另存为/导出给的裸文件名）请 ArkTS 弹「保存位置」选择器落盘。
            let result = if path.starts_with('/') {
                std::fs::write(path, bytes).map_err(|e| format!("write '{path}': {e}"))
            } else {
                bridge::request("savebytes", path, bytes)
                    .map(|(_, _)| ())
                    .map_err(|e| format!("write '{path}' failed: {e}"))
            };
            if result.is_ok() {
                log::info!("[dc] write: '{path}' ({} bytes) ok", bytes.len());
            }
            result
        })),
        open_async: Some(Box::new(move |request| {
            // 打开/放置：向 ArkTS 发 'open' 请求 → Index.ets::pickDocument 弹系统文件选择器，
            // 选中的文件被复制进沙箱 .inbox 并回传真实路径。bridge::request 会阻塞本 worker 线程
            // 直到 ArkTS 回包（选择器跑在 ArkTS 线程上，二者互不阻塞）。拿到路径后入队 OpenPath，
            // 由主循环「下一帧」open_into_app 载入——避免在 egui 帧内再借用 app 造成冲突。
            let purpose = request.purpose.clone();
            log::info!("[dc] open_async: purpose={purpose} → requesting ArkTS file picker");
            match bridge::request("open", &purpose, &[]) {
                Ok((path, _bytes)) if !path.trim().is_empty() => {
                    log::info!("[dc] open_async: picked {path} → queueing OpenPath");
                    send(Message::OpenPath(purpose, path));
                }
                Ok(_) => log::warn!("[dc] open_async: empty path (user cancelled?)"),
                Err(e) => log::warn!("[dc] open_async: cancelled/failed: {e}"),
            }
        })),
        inbox: Some(inbox),
        download: Some(Box::new(move |name: &str, bytes: &[u8]| {
            // 保存 / 另存为（app.save / app.saveDialog / saveCopy 均收敛到这里）：
            // 向 ArkTS 发 'savebytes' 请求 → Index.ets::saveBytes 弹「保存位置」选择器，
            // 把字节写到用户所选 URI，回包即完成。bridge::request 阻塞本 worker 线程直到回包
            // （选择器跑在 ArkTS 线程，互不阻塞）。name 为建议文件名（带扩展名）。
            log::info!("[dc] download/save: '{name}' ({} bytes) → saveBytes picker", bytes.len());
            bridge::request("savebytes", name, bytes)
                .map(|(_, _)| ())
                .map_err(|e| format!("save '{name}' failed: {e}"))
        })),
        clipboard_text: None,
        clipboard_image: None,
        // v0.23.0：clipboard_change 已被 clipboard_write/clipboard_own/clipboard_objects 取代，
        // 新增 pick_folder/open_path/clipboard_svg/screen_capture 均为 Option；鸿蒙宿主一律置
        // None（与 v0.22.0  posture 一致：剪贴板/文件夹/截屏能力不接线，上游自行降级）。
        pick_folder: None,
        open_path: None,
        clipboard_svg: None,
        clipboard_write: None,
        clipboard_own: None,
        clipboard_objects: None,
        screen_capture: None,
        window_frame: None,
        pointer: None,
        // v0.21.1 引入、v0.22.0/v0.23.0 仍在的字段。鸿蒙打开走 open_async/inbox（ArkTS 选择器落沙箱），
        // 不启用上游的「后台读文件」路径（app.open_document / designcraft_engine::io::is_file），
        // 保持与 v0.21.0 一致的打开流程，避免引入未验证的分支。
        open_in_background: false,
    }
}

/// 打开文件：走 `app.run("file.open", {path})` 命令通道。
#[cfg(target_env = "ohos")]
fn open_into_app(app: &mut DesignApp, path: &str) {
    match app.run("file.open", serde_json::json!({ "path": path })) {
        Ok(v) => {
            let s = v.to_string();
            let s = s.chars().take(120).collect::<String>();
            log::info!("[dc] open ok: {path} {s}");
        }
        Err(e) => {
            log::warn!("[dc] open failed for {path}: {e}");
            bridge::notify(0, "error", &format!("open: {e}"), &[]);
        }
    }
}

#[cfg(not(target_env = "ohos"))]
fn worker(_config: Config, _rx: mpsc::Receiver<Message>) {
    bridge::notify(0, "error", "Native host requires an OHOS target", &[]);
}
