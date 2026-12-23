#![doc = include_str!("../README.md")]
#![windows_subsystem = "windows"]
#![warn(missing_docs)]

mod midi;

use std::io::{BufRead, BufReader, Seek};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use anyhow::{Result, anyhow};
use egui::{
    self, FontFamily, FontId, Margin,
    style::{Spacing, TextStyle},
    vec2,
};
use simple_logger::SimpleLogger;

/// Size of the native application window
const WINDOW_SIZE: egui::Vec2 = egui::vec2(450.0, 340.0);

/// Max number of frames per second
const FPS_LIMIT: u32 = 25;

////////////////////////////////////////////////////////////////////////////////

/// Starts the application
fn main() {
    SimpleLogger::new()
        .with_level(log::LevelFilter::Info)
        .with_module_level(env!("CARGO_CRATE_NAME"), log::LevelFilter::Debug)
        .init()
        .unwrap();

    let native_options = eframe::NativeOptions {
        viewport: egui::ViewportBuilder::default()
            .with_inner_size(WINDOW_SIZE)
            .with_min_inner_size(WINDOW_SIZE)
            .with_resizable(false)
            .with_drag_and_drop(true),
        #[cfg(feature = "glow")]
        renderer: eframe::Renderer::Glow,
        ..eframe::NativeOptions::default()
    };
    eframe::run_native(
        "SysEx Drop",
        native_options,
        Box::new(|cc| {
            cc.egui_ctx.all_styles_mut(|style| {
                style.text_styles = [
                    (
                        TextStyle::Small,
                        FontId::new(11.0, FontFamily::Proportional),
                    ),
                    (TextStyle::Body, FontId::new(14.0, FontFamily::Proportional)),
                    (
                        TextStyle::Button,
                        FontId::new(14.0, FontFamily::Proportional),
                    ),
                    (
                        TextStyle::Heading,
                        FontId::new(18.0, FontFamily::Proportional),
                    ),
                    (
                        TextStyle::Monospace,
                        FontId::new(14.0, FontFamily::Monospace),
                    ),
                ]
                .into();
                style.spacing = Spacing {
                    item_spacing: vec2(6.0, 6.0),
                    window_margin: Margin::same(8),
                    button_padding: vec2(16.0, 5.0),
                    icon_width: 16.0,
                    ..Default::default()
                };
            });
            Ok(Box::new(App::new(cc)))
        }),
    )
    .ok();
}

////////////////////////////////////////////////////////////////////////////////

/// Application data and state
#[derive(serde::Deserialize, serde::Serialize)]
#[serde(default)]
pub struct App {
    /// Selected file path
    #[serde(skip)]
    file_path: Option<std::path::PathBuf>,

    /// File type
    #[serde(skip)]
    file_type: Option<FileType>,

    /// File size in bytes
    #[serde(skip)]
    file_size: u64,

    /// No of packets in file
    #[serde(skip)]
    file_packet_count: usize,

    /// Selected MIDI device
    selected_device: Option<String>,

    /// Interval in ms between packets
    packet_interval: u64,

    /// Auto-start enabled flag
    auto_start: bool,

    /// Always on top flag
    always_on_top: bool,

    /// Transfer state
    #[serde(skip)]
    transfer_state: TransferState,

    /// Transfer progress in range 0..1, representing 0..100%
    #[serde(skip)]
    transfer_progress: f32,

    /// MIDI handler
    #[serde(skip)]
    midi: Arc<Mutex<midi::MidiConnector>>,

    /// Last error message
    #[serde(skip)]
    error_message: Option<String>,

    /// Channel for passing event messages
    #[serde(skip)]
    message_channel: (
        std::sync::mpsc::Sender<Message>,
        std::sync::mpsc::Receiver<Message>,
    ),

    /// MPSC sender to cancel the transmit thread
    #[serde(skip)]
    transmit_thread_sender: Option<std::sync::mpsc::Sender<bool>>,

    /// Time interval between frames
    #[serde(skip)]
    frame_interval: std::time::Duration,

    /// Total number of rendered frames
    #[serde(skip)]
    frame_count: u32,

    /// Zoom factor.
    zoom_factor: f32,
}

////////////////////////////////////////////////////////////////////////////////

/// File type
pub enum FileType {
    /// Raw SysEx file
    SysEx,

    /// Standard MIDI file
    SMF,
}

impl FileType {
    /// Create new file type from path
    ///
    /// TODO: check content to detect type, not just extension
    pub fn from_path(path: &std::path::Path) -> Result<Self> {
        let extension = path.extension().and_then(std::ffi::OsStr::to_str);
        let file_type = match extension {
            Some(ext) if ext.to_lowercase() == "mid" => FileType::SMF,
            _ => FileType::SysEx,
        };

        Ok(file_type)
    }
}

////////////////////////////////////////////////////////////////////////////////

/// Event messages for application actions
#[derive(Debug, Clone)]
pub enum Message {
    /// Initialization on startup
    Init,

    /// Force rescanning of devices
    RescanDevices,

    /// Select a device by name
    SelectDevice(String),

    /// Start the transfer
    StartTransfer,

    /// Packet with number transferred
    PacketTransferred(usize),

    /// Transfer finished successfully
    TransferFinished,

    /// Transfer cancelled
    TransferCancelled,

    /// Error with text message
    Error(String),
}

////////////////////////////////////////////////////////////////////////////////

/// Transfer states
#[derive(PartialEq, Eq)]
pub enum TransferState {
    /// Initial state
    Idle,

    /// Transfer is in progress
    Running,

    /// Transfer is finished
    Finished,

    /// Transfer was cancelled
    Cancelled,
}

////////////////////////////////////////////////////////////////////////////////

impl Default for App {
    fn default() -> Self {
        Self {
            file_path: None,
            file_type: None,
            file_size: 0,
            file_packet_count: 0,
            selected_device: None,
            packet_interval: 20,
            auto_start: false,
            always_on_top: false,
            transfer_state: TransferState::Idle,
            transfer_progress: 0.0,
            midi: Arc::new(Mutex::new(midi::MidiConnector::new())),
            error_message: None,
            message_channel: std::sync::mpsc::channel(),
            transmit_thread_sender: None,
            frame_interval: std::time::Duration::from_secs_f64(1.0 / FPS_LIMIT as f64),
            frame_count: 0,
            zoom_factor: 1.0,
        }
    }
}

impl eframe::App for App {
    /// Called by the frame work to save state before shutdown
    fn save(&mut self, storage: &mut dyn eframe::Storage) {
        log::debug!("Saving persistent data.");
        eframe::set_value(storage, eframe::APP_KEY, self);
    }

    fn logic(&mut self, ctx: &egui::Context, _frame: &mut eframe::Frame) {
        while let Ok(message) = self.message_channel.1.try_recv() {
            self.process_message(&message, ctx);
        }

        // Continuous run mode is required for message processing
        ctx.request_repaint_after(Duration::from_millis(1000 / FPS_LIMIT as u64));
    }

    /// Called each time the UI needs repainting, which may be many times per second.
    fn ui(&mut self, ui: &mut egui::Ui, _frame: &mut eframe::Frame) {
        // Set initial always-on-top state and zoom factor once on startup.
        if self.frame_count == 1 {
            ui.ctx()
                .send_viewport_cmd(egui::ViewportCommand::WindowLevel(if self.always_on_top {
                    egui::WindowLevel::AlwaysOnTop
                } else {
                    egui::WindowLevel::Normal
                }));
            ui.ctx().send_viewport_cmd(egui::ViewportCommand::InnerSize(
                WINDOW_SIZE * self.zoom_factor,
            ));
        }

        let zoom_factor = ui.ctx().zoom_factor();
        if self.zoom_factor != zoom_factor {
            ui.ctx()
                .send_viewport_cmd(egui::ViewportCommand::InnerSize(WINDOW_SIZE * zoom_factor));
            self.zoom_factor = zoom_factor;
        }

        // Bottom panel with app version
        egui::Panel::bottom("bottom_panel").show(ui, |ui| {
            ui.set_height(25.0);
            ui.add_space(4.0);
            ui.horizontal(|ui| {
                ui.label(format!("v{}", env!("CARGO_PKG_VERSION")));
                egui::warn_if_debug_build(ui);
                ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                    ui.hyperlink_to("Project homepage", env!("CARGO_PKG_HOMEPAGE"));
                });
            });
        });

        egui::CentralPanel::default().show(ui, |ui| {
            ui.add_space(10.0);

            ui.scope(|ui| {
                if self.transfer_state == TransferState::Running {
                    ui.disable();
                }

                device_selection(
                    ui,
                    self.midi.lock().unwrap().get_outputs(),
                    self.selected_device.to_owned(),
                    &self.message_channel.0,
                );

                ui.add_space(20.0);

                ui.group(|ui| {
                    ui.set_width(ui.available_width());
                    ui.set_height(70.0);

                    ui.centered_and_justified(|ui| {
                        if !ui.ctx().input(|i| i.raw.hovered_files.is_empty())
                            && self.transfer_state != TransferState::Running
                        {
                            // Files hovered
                            egui::Frame::group(ui.style())
                                .stroke(egui::Stroke::new(1.0, egui::Color32::YELLOW))
                                .show(ui, |ui| {
                                    ui.label("Drop file to open");
                                });
                        } else if self.file_path.is_some() {
                            let basename = self.file_path.as_ref().unwrap().file_name().unwrap();
                            egui::Grid::new("file_info").show(ui, |ui| {
                                ui.label("File:");
                                ui.label(basename.to_str().unwrap_or("Invalid filename"))
                                    .on_hover_text(
                                        self.file_path
                                            .as_ref()
                                            .unwrap()
                                            .to_str()
                                            .unwrap_or("Invalid filename"),
                                    );
                                ui.end_row();
                                ui.label("Size:");
                                ui.label(format!("{}", self.file_size))
                                    .on_hover_text("File size in bytes");
                                ui.end_row();
                                ui.label("Packets:");
                                ui.label(format!("{}", self.file_packet_count))
                                    .on_hover_text("Total number of packets in file");
                                ui.end_row();
                            });
                        } else {
                            ui.label("Drop a SysEx file here!");
                        }
                    });

                    // Files dropped
                    if !ui.ctx().input(|i| i.raw.dropped_files.is_empty())
                        && self.transfer_state != TransferState::Running
                    {
                        let dropped_files = ui.ctx().input(|i| i.raw.dropped_files.clone());
                        if let Some(file) = dropped_files.into_iter().next() {
                            self.transfer_progress = 0.0;
                            self.transfer_state = TransferState::Idle;
                            match self.process_file(file.path()) {
                                Ok(()) => {
                                    self.error_message = None;
                                    if self.auto_start {
                                        self.message_channel.0.send(Message::StartTransfer).ok();
                                    }
                                }
                                Err(error) => {
                                    self.error_message = Some(error.to_string());
                                }
                            }
                        }
                    }
                });

                ui.add_space(10.0);

                egui::Grid::new("settings").num_columns(2).show(ui, |ui| {
                    ui.set_height(40.0);
                    ui.with_layout(egui::Layout::left_to_right(egui::Align::Center), |ui| {
                        ui.set_height(ui.available_height());
                        ui.label("Delay between packets:");
                        ui.add_sized(
                            [70.0, 20.0],
                            egui::DragValue::new(&mut self.packet_interval)
                                .range(std::ops::RangeInclusive::new(1, 5000))
                                .clamp_existing_to_range(true)
                                .speed(1.0),
                        )
                        .on_hover_text("Hold SHIFT while dragging\n for fine-adjustments");
                        ui.label("ms");
                    });
                    ui.with_layout(egui::Layout::top_down(egui::Align::Max), |ui| {
                        ui.set_width(110.0);
                        ui.with_layout(egui::Layout::top_down(egui::Align::Min), |ui| {
                            ui.set_width(ui.available_width());
                            ui.set_height(ui.available_height());
                            ui.checkbox(&mut self.auto_start, "Auto-Start")
                                .on_hover_text("Start immediately after dropping a file");
                            let mut always_on_top = self.always_on_top;
                            ui.checkbox(&mut always_on_top, "Always on top")
                                .on_hover_text("Keep application window on top of others");
                            if always_on_top != self.always_on_top {
                                ui.ctx()
                                    .send_viewport_cmd(egui::ViewportCommand::WindowLevel(
                                        if always_on_top {
                                            egui::WindowLevel::AlwaysOnTop
                                        } else {
                                            egui::WindowLevel::Normal
                                        },
                                    ));
                                self.always_on_top = always_on_top;
                            }
                        });
                    });
                    ui.end_row();
                });
            });

            ui.add_space(20.0);

            ui.scope(|ui| {
                if !(self.file_path.is_some() && self.error_message.is_none()) {
                    ui.disable();
                }

                ui.horizontal(|ui| {
                    ui.vertical(|ui| {
                        ui.add_space(4.0);
                        ui.add(
                            egui::ProgressBar::new(self.transfer_progress)
                                .show_percentage()
                                .desired_width(ui.available_width() - 100.0)
                                .animate(self.transfer_state == TransferState::Running),
                        );
                    });
                    ui.centered_and_justified(|ui| {
                        if self.transfer_state != TransferState::Running {
                            if ui
                                .button("Start")
                                .on_hover_text("Send file to the device")
                                .clicked()
                            {
                                self.message_channel.0.send(Message::StartTransfer).ok();
                            };
                        } else if ui
                            .button("Cancel")
                            .on_hover_text("Cancel file transfer")
                            .clicked()
                        {
                            self.transmit_thread_sender
                                .as_ref()
                                .unwrap()
                                .send(true)
                                .ok();
                        };
                    });
                });
            });

            ui.add_space(12.0);

            ui.vertical_centered(|ui| {
                if let Some(error_message) = &self.error_message {
                    ui.add(egui::Label::new(
                        egui::RichText::new(format!("Error: {}", error_message))
                            .color(egui::Color32::RED),
                    ));
                } else if self.file_path.is_none() {
                    ui.add(egui::Label::new("No file selected."));
                } else {
                    match self.transfer_state {
                        TransferState::Idle => {
                            ui.add(egui::Label::new(
                                egui::RichText::new("Press start to send the file.")
                                    .color(egui::Color32::YELLOW),
                            ));
                        }
                        TransferState::Running => {
                            ui.add(egui::Label::new("Transfer in progress."));
                        }
                        TransferState::Finished => {
                            ui.add(egui::Label::new(
                                egui::RichText::new("Transfer finished.")
                                    .color(egui::Color32::GREEN),
                            ));
                        }
                        TransferState::Cancelled => {
                            ui.add(egui::Label::new(
                                egui::RichText::new("Transfer cancelled.")
                                    .color(egui::Color32::RED),
                            ));
                        }
                    }
                }
            });
        });

        self.frame_count += 1;
    }
}

impl App {
    /// Create the application
    pub fn new(cc: &eframe::CreationContext<'_>) -> Self {
        let app = if let Some(storage) = cc.storage {
            eframe::get_value(storage, eframe::APP_KEY).unwrap_or_default()
        } else {
            Self::default()
        };

        cc.egui_ctx.set_visuals(egui::Visuals::dark());

        app.message_channel.0.send(Message::Init).ok();

        let message_sender = app.message_channel.0.clone();
        std::thread::spawn(move || {
            loop {
                message_sender.send(Message::RescanDevices).ok();
                std::thread::sleep(std::time::Duration::from_millis(250));
            }
        });

        app
    }

    /// Process an event message
    fn process_message(&mut self, message: &Message, ctx: &egui::Context) {
        match message {
            Message::Init => {
                ctx.send_viewport_cmd(egui::ViewportCommand::InnerSize(WINDOW_SIZE));
            }
            Message::RescanDevices => {
                let mut midi = self.midi.lock().unwrap();
                let ports_changed = midi.scan_ports();
                if ports_changed && let Some(device) = &self.selected_device {
                    self.message_channel
                        .0
                        .send(Message::SelectDevice(device.to_owned()))
                        .ok();
                }
            }
            Message::SelectDevice(name) => {
                log::debug!("Device {} selected.", name);
                match self.midi.lock().unwrap().select_output(name.to_string()) {
                    Ok(()) => self.error_message = None,
                    Err(err) => self.error_message = Some(err.to_string()),
                }

                self.selected_device = Some(name.to_owned())
            }
            Message::StartTransfer => {
                self.transfer_state = TransferState::Running;
                let file_path = self.file_path.as_ref().unwrap().clone();
                let midi = self.midi.clone();
                let packet_interval = self.packet_interval;
                let message_sender = self.message_channel.0.clone();
                let message_sender_result = self.message_channel.0.clone();
                let (sender, receiver): (
                    std::sync::mpsc::Sender<bool>,
                    std::sync::mpsc::Receiver<bool>,
                ) = std::sync::mpsc::channel();
                self.transmit_thread_sender = Some(sender);
                std::thread::spawn(move || {
                    let result = send_sysex(
                        file_path,
                        midi,
                        std::time::Duration::from_millis(packet_interval),
                        message_sender,
                        receiver,
                    );
                    match result {
                        Ok(finished) => {
                            if finished {
                                message_sender_result.send(Message::TransferFinished).ok();
                            } else {
                                message_sender_result.send(Message::TransferCancelled).ok();
                            }
                        }
                        Err(error) => {
                            message_sender_result
                                .send(Message::Error(format!("{}", error)))
                                .ok();
                        }
                    }
                });
            }
            Message::PacketTransferred(packet_count) => {
                self.transfer_progress = (*packet_count as f32) / (self.file_packet_count as f32)
            }
            Message::TransferFinished => {
                self.transfer_state = TransferState::Finished;
            }
            Message::TransferCancelled => {
                self.transfer_state = TransferState::Cancelled;
            }
            Message::Error(error) => self.error_message = Some(error.to_string()),
        }
    }

    /// Process the file dropped onto the window
    fn process_file(&mut self, path: &std::path::Path) -> Result<()> {
        // Reset file info initially
        self.file_path = None;
        self.file_type = None;
        self.file_size = 0;
        self.file_packet_count = 0;

        let file_type = FileType::from_path(path)?;

        let mut file = std::fs::File::open(path)?;
        let file_size = file.seek(std::io::SeekFrom::End(0))?;
        file.rewind()?;

        let mut packet_count = 0;

        match file_type {
            FileType::SysEx => {
                let mut buf_reader = BufReader::new(file);
                loop {
                    let mut data = Vec::new();
                    let data_length = buf_reader.read_until(midi::SYSEX_END_BYTE, &mut data)?;
                    if data_length == 0 {
                        // End of file
                        break;
                    }
                    if data[0] != midi::SYSEX_START_BYTE {
                        return Err(anyhow!(Error::NoStartByte));
                    }
                    if data[data_length - 1] != midi::SYSEX_END_BYTE {
                        return Err(anyhow!(Error::NoEndByte));
                    }
                    packet_count += 1;
                }
            }
            FileType::SMF => {
                let content = std::fs::read(path)?;
                let smf = midly::Smf::parse(&content)?;
                for track in smf.tracks {
                    for event in track {
                        if let midly::TrackEventKind::SysEx(_) = event.kind {
                            packet_count += 1;
                        }
                    }
                }
            }
        }

        if packet_count == 0 {
            return Err(anyhow!(Error::NoPackets));
        }

        // File is valid, so set the info fields
        self.file_path = Some(path.to_path_buf());
        self.file_type = Some(file_type);
        self.file_size = file_size;
        self.file_packet_count = packet_count;

        Ok(())
    }
}

/// Show combobox with devices
pub fn device_selection(
    ui: &mut egui::Ui,
    devices: &[String],
    selected_device: Option<String>,
    message_sender: &std::sync::mpsc::Sender<Message>,
) {
    let mut device_list = Vec::new();
    let mut device_index = 0;

    if !devices.is_empty() {
        for (index, device) in devices.iter().enumerate() {
            device_list.push((&device).to_string());

            if selected_device.is_some() && selected_device.as_ref().unwrap() == device {
                device_index = index;
            }
        }
    }

    let device_count = device_list.len();

    ui.horizontal(|ui| {
        ui.vertical(|ui| {
            ui.add_space(5.0);
            ui.label("Device:");
        });

        ui.scope(|ui| {
            if device_list.is_empty() {
                ui.disable();
            }

            let combo_box = egui::ComboBox::from_id_salt("device_list")
                .width(ui.available_width())
                .show_index(ui, &mut device_index, device_list.len(), |i| {
                    if device_count > 0 {
                        device_list[i].clone()
                    } else {
                        String::from("No devices found")
                    }
                });

            if combo_box.changed() && !devices.is_empty() {
                for (index, device) in devices.iter().enumerate() {
                    let d = devices.iter().find(|&x| x == device);
                    if d.is_some() && index == device_index {
                        message_sender
                            .send(Message::SelectDevice(device.to_string()))
                            .ok();
                    }
                }
            };
        });
    });
}

/// Sends the SysEx data, called in separate thread
fn send_sysex(
    file_path: std::path::PathBuf,
    midi: Arc<Mutex<midi::MidiConnector>>,
    packet_interval: std::time::Duration,
    message_sender: std::sync::mpsc::Sender<Message>,
    receiver: std::sync::mpsc::Receiver<bool>,
) -> Result<bool> {
    let file_type = FileType::from_path(file_path.as_path())?;

    match file_type {
        FileType::SysEx => {
            let file = std::fs::File::open(file_path)?;

            let mut buf_reader = BufReader::new(file);
            let mut packet_count = 0;

            loop {
                let mut data = Vec::new();
                let data_length = buf_reader.read_until(midi::SYSEX_END_BYTE, &mut data)?;
                if data_length == 0 {
                    // End of file
                    break;
                }
                packet_count += 1;
                message_sender.send(Message::PacketTransferred(packet_count))?;

                midi.lock().unwrap().send(&data);

                std::thread::sleep(packet_interval);

                if receiver.try_recv().is_ok() {
                    return Ok(false);
                }
            }
        }
        FileType::SMF => {
            let content = std::fs::read(file_path)?;
            let smf = midly::Smf::parse(&content)?;
            let mut packet_count = 0;

            for track in smf.tracks {
                for event in track {
                    if let midly::TrackEventKind::SysEx(data) = event.kind {
                        let mut message = vec![0xF0];
                        message.extend_from_slice(data);
                        packet_count += 1;
                        message_sender.send(Message::PacketTransferred(packet_count))?;

                        midi.lock().unwrap().send(&message);

                        std::thread::sleep(packet_interval);

                        if receiver.try_recv().is_ok() {
                            return Ok(false);
                        }
                    }
                }
            }
        }
    }

    Ok(true)
}

////////////////////////////////////////////////////////////////////////////////

/// Errors with associated messages
#[derive(Debug)]
pub enum Error {
    /// Sysex start byte not found in file
    NoStartByte,

    /// Sysex end byte not found in file
    NoEndByte,

    /// File does not contain any packets
    NoPackets,
}

impl std::error::Error for Error {}

impl std::fmt::Display for Error {
    fn fmt(&self, f: &mut std::fmt::Formatter) -> std::fmt::Result {
        write!(
            f,
            "{}",
            match self {
                Self::NoStartByte =>
                    format!("Start byte 0x{:02X} not found.", midi::SYSEX_START_BYTE),
                Self::NoEndByte => format!("End byte 0x{:02X} not found.", midi::SYSEX_END_BYTE),
                Self::NoPackets => "No sysex packets found.".to_string(),
            }
        )
    }
}
