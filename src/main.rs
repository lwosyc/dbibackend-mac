use std::collections::BTreeMap;
use std::fs::File;
use std::io::{Read, Seek, SeekFrom};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::thread;
use std::time::{Duration, Instant};

use eframe::egui;
use rusb::{Context, DeviceHandle, UsbContext};

const SWITCH_VID: u16 = 0x057E;
const SWITCH_PID: u16 = 0x3000;
const EP_OUT: u8 = 0x01;
const EP_IN: u8 = 0x81;

const MAGIC: &[u8; 4] = b"DBI0";
const CMD_ID_EXIT: u32 = 0;
const CMD_ID_FILE_RANGE: u32 = 2;
const CMD_ID_LIST: u32 = 3;

const CMD_TYPE_RESPONSE: u32 = 1;
const CMD_TYPE_ACK: u32 = 2;

const CHUNK_SIZE: usize = 0x10_0000; // 1 MiB

#[derive(Clone, Copy, PartialEq, Eq)]
enum Lang {
    Ru,
    En,
}

impl Lang {
    fn t<'a>(self, ru: &'a str, en: &'a str) -> &'a str {
        match self {
            Lang::Ru => ru,
            Lang::En => en,
        }
    }

    fn config_path() -> Option<PathBuf> {
        std::env::var_os("HOME").map(|h| PathBuf::from(h).join(".config/dbibackend-mac/lang"))
    }

    fn load() -> Self {
        if let Some(p) = Self::config_path() {
            if let Ok(s) = std::fs::read_to_string(p) {
                let s = s.trim();
                if s.eq_ignore_ascii_case("en") {
                    return Lang::En;
                }
                if s.eq_ignore_ascii_case("ru") {
                    return Lang::Ru;
                }
            }
        }
        for key in ["LC_ALL", "LANG"] {
            if let Ok(val) = std::env::var(key) {
                if val.to_ascii_lowercase().starts_with("ru") {
                    return Lang::Ru;
                }
            }
        }
        Lang::En
    }

    fn save(self) {
        if let Some(p) = Self::config_path() {
            if let Some(parent) = p.parent() {
                let _ = std::fs::create_dir_all(parent);
            }
            let _ = std::fs::write(p, match self {
                Lang::Ru => "ru\n",
                Lang::En => "en\n",
            });
        }
    }
}

#[derive(Clone)]
struct SharedState {
    files: Arc<Mutex<BTreeMap<String, PathBuf>>>,
    logs: Arc<Mutex<Vec<String>>>,
    running: Arc<AtomicBool>,
    connected: Arc<AtomicBool>,
    bytes_sent: Arc<AtomicU64>,
    current_file: Arc<Mutex<String>>,
}

impl SharedState {
    fn new() -> Self {
        Self {
            files: Arc::new(Mutex::new(BTreeMap::new())),
            logs: Arc::new(Mutex::new(vec!["Готово. Добавь .nsp/.nsz/.xci или папку и нажми «Запустить сервер».".into()])),
            running: Arc::new(AtomicBool::new(false)),
            connected: Arc::new(AtomicBool::new(false)),
            bytes_sent: Arc::new(AtomicU64::new(0)),
            current_file: Arc::new(Mutex::new(String::new())),
        }
    }

    fn log(&self, msg: impl Into<String>) {
        let mut logs = self.logs.lock().unwrap();
        logs.push(msg.into());
        if logs.len() > 300 {
            let drain = logs.len() - 300;
            logs.drain(0..drain);
        }
    }

    fn add_path(&self, path: &Path) {
        if path.is_file() {
            if let Some(name) = path.file_name().and_then(|s| s.to_str()) {
                let ext = path
                    .extension()
                    .and_then(|e| e.to_str())
                    .map(|e| e.to_ascii_lowercase())
                    .unwrap_or_default();
                if matches!(ext.as_str(), "nsp" | "nsz" | "xci" | "xcz") {
                    self.files
                        .lock()
                        .unwrap()
                        .insert(name.to_string(), path.to_path_buf());
                }
            }
        } else if path.is_dir() {
            if let Ok(entries) = std::fs::read_dir(path) {
                for entry in entries.flatten() {
                    let p = entry.path();
                    self.add_path(&p);
                }
            }
        }
    }
}

fn pack_header(cmd_type: u32, cmd_id: u32, data_size: u32) -> [u8; 16] {
    let mut buf = [0u8; 16];
    buf[0..4].copy_from_slice(MAGIC);
    buf[4..8].copy_from_slice(&cmd_type.to_le_bytes());
    buf[8..12].copy_from_slice(&cmd_id.to_le_bytes());
    buf[12..16].copy_from_slice(&data_size.to_le_bytes());
    buf
}

fn parse_header(buf: &[u8]) -> Option<(u32, u32, u32)> {
    if buf.len() < 16 || &buf[0..4] != MAGIC {
        return None;
    }
    let cmd_type = u32::from_le_bytes(buf[4..8].try_into().ok()?);
    let cmd_id = u32::from_le_bytes(buf[8..12].try_into().ok()?);
    let data_size = u32::from_le_bytes(buf[12..16].try_into().ok()?);
    Some((cmd_type, cmd_id, data_size))
}

fn write_all_bulk(handle: &DeviceHandle<Context>, mut data: &[u8]) -> rusb::Result<()> {
    while !data.is_empty() {
        let chunk = &data[..data.len().min(0x10000)]; // 64 KiB max per macOS IOUSBHostPipe transfer
        let written = handle.write_bulk(EP_OUT, chunk, Duration::from_secs(60))?;
        if written == 0 {
            return Err(rusb::Error::Pipe);
        }
        data = &data[written..];
    }
    Ok(())
}

fn read_exact_bulk(
    handle: &DeviceHandle<Context>,
    buf: &mut [u8],
    running: &AtomicBool,
) -> rusb::Result<()> {
    let mut offset = 0;
    while offset < buf.len() {
        if !running.load(Ordering::Relaxed) {
            return Err(rusb::Error::Interrupted);
        }
        match handle.read_bulk(EP_IN, &mut buf[offset..], Duration::ZERO) {
            Ok(n) => {
                if n == 0 {
                    return Err(rusb::Error::Pipe);
                }
                offset += n;
            }
            Err(rusb::Error::Timeout) => continue,
            Err(e) => return Err(e),
        }
    }
    Ok(())
}

fn open_switch(ctx: &Context) -> rusb::Result<Option<DeviceHandle<Context>>> {
    let devices = ctx.devices()?;
    for dev in devices.iter() {
        let desc = dev.device_descriptor()?;
        if desc.vendor_id() == SWITCH_VID && desc.product_id() == SWITCH_PID {
            let handle = dev.open()?;
            let _ = handle.set_auto_detach_kernel_driver(true);
            handle.claim_interface(0)?;
            return Ok(Some(handle));
        }
    }
    Ok(None)
}

fn handle_session(handle: &DeviceHandle<Context>, state: &SharedState) -> Result<(), String> {
    let mut hdr = [0u8; 16];
    let mut io_buf = vec![0u8; CHUNK_SIZE];

    while state.running.load(Ordering::Relaxed) {
        read_exact_bulk(handle, &mut hdr, &state.running)
            .map_err(|e| format!("read_hdr: {e:?}"))?;
        let Some((_cmd_type, cmd_id, data_size)) = parse_header(&hdr) else {
            continue;
        };

        match cmd_id {
            CMD_ID_EXIT => {
                state.log("Switch завершил сессию (CMD_ID_EXIT).");
                write_all_bulk(handle, &pack_header(CMD_TYPE_RESPONSE, CMD_ID_EXIT, 0))
                    .map_err(|e| format!("exit_write: {e:?}"))?;
                state.running.store(false, Ordering::Relaxed);
                break;
            }
            CMD_ID_LIST => {
                let list_str = {
                    let files = state.files.lock().unwrap();
                    let mut s = String::new();
                    for name in files.keys() {
                        s.push_str(name);
                        s.push('\n');
                    }
                    s
                };
                let bytes = list_str.as_bytes();
                state.log(format!("Отправка списка файлов ({} Б)...", bytes.len()));
                write_all_bulk(
                    handle,
                    &pack_header(CMD_TYPE_RESPONSE, CMD_ID_LIST, bytes.len() as u32),
                )
                .map_err(|e| format!("list_hdr: {e:?}"))?;
                if !bytes.is_empty() {
                    let mut ack = [0u8; 16];
                    read_exact_bulk(handle, &mut ack, &state.running)
                        .map_err(|e| format!("list_ack: {e:?}"))?;
                    write_all_bulk(handle, bytes).map_err(|e| format!("list_data: {e:?}"))?;
                }
            }
            CMD_ID_FILE_RANGE => {
                write_all_bulk(
                    handle,
                    &pack_header(CMD_TYPE_ACK, CMD_ID_FILE_RANGE, data_size),
                )
                .map_err(|e| format!("range_ack: {e:?}"))?;

                let mut range_hdr = vec![0u8; data_size as usize];
                read_exact_bulk(handle, &mut range_hdr, &state.running)
                    .map_err(|e| format!("range_hdr({data_size}): {e:?}"))?;
                if range_hdr.len() < 16 {
                    return Err("range_hdr < 16".into());
                }

                let range_size = u32::from_le_bytes(range_hdr[0..4].try_into().unwrap());
                let range_offset = u64::from_le_bytes(range_hdr[4..12].try_into().unwrap());
                let name_len = u32::from_le_bytes(range_hdr[12..16].try_into().unwrap()) as usize;
                let end = (16 + name_len).min(range_hdr.len());
                let name = String::from_utf8_lossy(&range_hdr[16..end])
                    .trim_end_matches('\0')
                    .to_string();

                let path = {
                    let files = state.files.lock().unwrap();
                    files.get(&name).cloned()
                };

                let Some(path) = path else {
                    state.log(format!("Файл не найден в списке: {name}"));
                    return Err(format!("not_found: {name}"));
                };

                *state.current_file.lock().unwrap() = name.clone();
                write_all_bulk(
                    handle,
                    &pack_header(CMD_TYPE_RESPONSE, CMD_ID_FILE_RANGE, range_size),
                )
                .map_err(|e| format!("range_resp: {e:?}"))?;

                let mut ack = [0u8; 16];
                read_exact_bulk(handle, &mut ack, &state.running)
                    .map_err(|e| format!("range_data_ack: {e:?}"))?;

                let mut file = File::open(&path).map_err(|e| format!("file_open: {e}"))?;
                file.seek(SeekFrom::Start(range_offset))
                    .map_err(|e| format!("file_seek: {e}"))?;

                let mut remaining = range_size as usize;
                while remaining > 0 {
                    if !state.running.load(Ordering::Relaxed) {
                        return Err("interrupted".into());
                    }
                    let to_read = remaining.min(CHUNK_SIZE);
                    file.read_exact(&mut io_buf[..to_read])
                        .map_err(|e| format!("file_read: {e}"))?;
                    write_all_bulk(handle, &io_buf[..to_read])
                        .map_err(|e| format!("usb_write: {e:?}"))?;
                    remaining -= to_read;
                    state.bytes_sent.fetch_add(to_read as u64, Ordering::Relaxed);
                }
            }
            other => {
                state.log(format!("Неизвестная команда DBI: {other}"));
            }
        }
    }
    Ok(())
}

fn run_server_thread(state: SharedState) {
    let Ok(ctx) = Context::new() else {
        state.log("Ошибка инициализации libusb.");
        state.running.store(false, Ordering::Relaxed);
        return;
    };

    state.log("Ожидание Switch в режиме DBI → Install title from DBIbackend...");

    while state.running.load(Ordering::Relaxed) {
        match open_switch(&ctx) {
            Ok(Some(handle)) => {
                state.connected.store(true, Ordering::Relaxed);
                state.log("Switch подключён (057E:3000)!");
                if let Err(e) = handle_session(&handle, &state) {
                    if state.running.load(Ordering::Relaxed) {
                        state.log(format!("Соединение прервано ({e}), переподключение..."));
                    }
                }
                let _ = handle.release_interface(0);
                state.connected.store(false, Ordering::Relaxed);
                *state.current_file.lock().unwrap() = String::new();
            }
            Ok(None) => {
                thread::sleep(Duration::from_millis(500));
            }
            Err(e) => {
                state.log(format!("USB ошибка: {e:?}"));
                thread::sleep(Duration::from_secs(1));
            }
        }
    }

    state.connected.store(false, Ordering::Relaxed);
    state.log("Сервер остановлен.");
}

struct DbiApp {
    state: SharedState,
    last_bytes: u64,
    last_tick: Instant,
    speed_mbps: f64,
    lang: Lang,
}

impl DbiApp {
    fn new(state: SharedState) -> Self {
        Self {
            state,
            last_bytes: 0,
            last_tick: Instant::now(),
            speed_mbps: 0.0,
            lang: Lang::load(),
        }
    }
}

impl eframe::App for DbiApp {
    fn update(&mut self, ctx: &egui::Context, _frame: &mut eframe::Frame) {
        let now = Instant::now();
        let dt = now.duration_since(self.last_tick).as_secs_f64();
        if dt >= 0.5 {
            let cur = self.state.bytes_sent.load(Ordering::Relaxed);
            let delta = cur.saturating_sub(self.last_bytes);
            self.speed_mbps = (delta as f64 / (1024.0 * 1024.0)) / dt;
            self.last_bytes = cur;
            self.last_tick = now;
        }

        // Handle Drag & Drop onto the window
        ctx.input(|i| {
            for dropped in &i.raw.dropped_files {
                if let Some(path) = &dropped.path {
                    self.state.add_path(path);
                }
            }
        });

        let running = self.state.running.load(Ordering::Relaxed);
        let connected = self.state.connected.load(Ordering::Relaxed);
        if running {
            ctx.request_repaint_after(Duration::from_millis(200));
        }

        egui::CentralPanel::default().show(ctx, |ui| {
            let lang = self.lang;
            ui.horizontal(|ui| {
                ui.heading(lang.t("DBIBackend для macOS (Rust + libusb)", "DBIBackend for macOS (Rust + libusb)"));
                ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                    let toggle_label = match lang {
                        Lang::Ru => "RU / EN",
                        Lang::En => "EN / RU",
                    };
                    if ui.button(toggle_label).clicked() {
                        self.lang = match self.lang {
                            Lang::Ru => Lang::En,
                            Lang::En => Lang::Ru,
                        };
                        self.lang.save();
                    }
                });
            });
            ui.add_space(6.0);

            ui.horizontal(|ui| {
                ui.add_enabled_ui(!running, |ui| {
                    if ui.button(lang.t("Добавить файлы (.nsp/.nsz/.xci)", "Add Files (.nsp/.nsz/.xci)")).clicked() {
                        if let Some(paths) = rfd::FileDialog::new()
                            .add_filter("Switch Packages", &["nsp", "nsz", "xci", "xcz"])
                            .pick_files()
                        {
                            for p in paths {
                                self.state.add_path(&p);
                            }
                        }
                    }
                    if ui.button(lang.t("Добавить папку", "Add Folder")).clicked() {
                        if let Some(dir) = rfd::FileDialog::new().pick_folder() {
                            self.state.add_path(&dir);
                        }
                    }
                    if ui.button(lang.t("Очистить", "Clear")).clicked() {
                        self.state.files.lock().unwrap().clear();
                    }
                });

                ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                    if running {
                        if ui.button(lang.t("Остановить", "Stop")).clicked() {
                            self.state.running.store(false, Ordering::Relaxed);
                        }
                    } else {
                        let has_files = !self.state.files.lock().unwrap().is_empty();
                        if ui
                            .add_enabled(has_files, egui::Button::new(lang.t("Запустить сервер", "Start Server")))
                            .clicked()
                        {
                            self.state.bytes_sent.store(0, Ordering::Relaxed);
                            self.last_bytes = 0;
                            self.state.running.store(true, Ordering::Relaxed);
                            let st = self.state.clone();
                            thread::spawn(move || run_server_thread(st));
                        }
                    }
                });
            });

            ui.add_space(6.0);
            let total_mb = self.state.bytes_sent.load(Ordering::Relaxed) as f64 / (1024.0 * 1024.0);
            let cur_file = self.state.current_file.lock().unwrap().clone();
            let status_text = if connected {
                format!(
                    "{}: {:.1} {} | {:.1} {}{}",
                    lang.t("Подключён | Передано", "Connected | Sent"),
                    total_mb,
                    lang.t("МБ", "MB"),
                    self.speed_mbps,
                    lang.t("МБ/с", "MB/s"),
                    if cur_file.is_empty() {
                        String::new()
                    } else {
                        format!(" | {cur_file}")
                    }
                )
            } else if running {
                lang.t(
                    "Ожидание Switch (DBI → Install title from DBIbackend)...",
                    "Waiting for Switch (DBI → Install title from DBIbackend)...",
                )
                .to_string()
            } else {
                lang.t(
                    "Остановлен — можно перетащить файлы или папку прямо в окно",
                    "Stopped — drag and drop files or folders here",
                )
                .to_string()
            };
            ui.label(status_text);
            ui.separator();

            ui.label(lang.t("Очередь файлов:", "File Queue:"));
            egui::ScrollArea::vertical()
                .id_salt("files_scroll")
                .max_height(150.0)
                .show(ui, |ui| {
                    let files = self.state.files.lock().unwrap();
                    if files.is_empty() {
                        ui.weak(lang.t("Пусто (перетащи .nsp/.nsz/.xci сюда)", "Empty (drop .nsp/.nsz/.xci here)"));
                    } else {
                        let unit = lang.t("ГБ", "GB");
                        for (name, path) in files.iter() {
                            let size_gb = std::fs::metadata(path)
                                .map(|m| m.len() as f64 / (1024.0 * 1024.0 * 1024.0))
                                .unwrap_or(0.0);
                            ui.label(format!("• {name}  ({size_gb:.2} {unit})"));
                        }
                    }
                });

            ui.separator();
            ui.label(lang.t("Лог:", "Log:"));
            egui::ScrollArea::vertical()
                .id_salt("log_scroll")
                .stick_to_bottom(true)
                .show(ui, |ui| {
                    let logs = self.state.logs.lock().unwrap();
                    for line in logs.iter() {
                        ui.monospace(line);
                    }
                });
        });
    }
}

fn main() -> eframe::Result<()> {
    let state = SharedState::new();
    for arg in std::env::args().skip(1) {
        state.add_path(Path::new(&arg));
    }

    let mut viewport = egui::ViewportBuilder::default()
        .with_inner_size([680.0, 480.0])
        .with_drag_and_drop(true);
    if let Ok(icon) = eframe::icon_data::from_png_bytes(include_bytes!("../icon.png")) {
        viewport = viewport.with_icon(Arc::new(icon));
    }

    let options = eframe::NativeOptions {
        viewport,
        ..Default::default()
    };

    eframe::run_native(
        "DBIBackend",
        options,
        Box::new(move |_cc| Ok(Box::new(DbiApp::new(state)))),
    )
}
