use crate::ble::send_ble_wakeup;
use crate::config::{
    camera_url, colors, config_file_path, load_config, save_config, AppConfig, APP_TITLE,
    MAX_FILES, MAX_LOG_CHARS,
};
use crate::discovery::{
    apply_network_camera_to_config, inspect_ble_gatt_services, run_full_discovery,
    DiscoveredBleCamera, DiscoveredNetworkCamera, DiscoveryReport,
};
use crate::network::{build_http_client, download_one, http_get_limited, open_rtsp_stream};
use crate::parser::{format_size, parse_file_records, FileRecord};
use chrono::Local;
use eframe::egui::{
    self, Align, Align2, Button, CentralPanel, Color32, Context, FontFamily, FontId, Frame, Grid,
    Layout, Margin, Pos2, ProgressBar, Rect, RichText, Rounding, ScrollArea, Sense, Stroke,
    TextEdit, Vec2,
};
use std::collections::{BTreeSet, HashMap};
use std::sync::mpsc::{self, Receiver, Sender};
use tokio::runtime::Handle;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum ActiveTab {
    Control,
    Settings,
}

#[derive(Debug)]
enum JobResult {
    Files(Vec<FileRecord>),
    Status,
    Download {
        completed: usize,
        total: usize,
    },
    Discovery(DiscoveryReport),
    BleGattInspected {
        mac: String,
        service_uuid: String,
        char_uuid: String,
    },
    Simple,
}

#[derive(Debug)]
enum AppEvent {
    Progress(f32, String),
    Log(String),
    Done(JobResult),
    Error(String),
}

#[derive(Debug, Clone)]
struct DialogModal {
    title: String,
    body: String,
    is_error: bool,
}

pub struct CameraApp {
    rt: Handle,
    tx: Sender<AppEvent>,
    rx: Receiver<AppEvent>,
    tab: ActiveTab,
    busy: bool,
    online: bool,
    config: AppConfig,
    draft_config: AppConfig,
    files: Vec<FileRecord>,
    selected_indices: BTreeSet<usize>,
    last_clicked_index: Option<usize>,
    progress_value: f32,
    progress_label: String,
    log_text: String,
    modal: Option<DialogModal>,
    discovery_open: bool,
    include_all_ble: bool,
    discovery_report: Option<DiscoveryReport>,
}

impl CameraApp {
    pub fn new(cc: &eframe::CreationContext<'_>, rt: Handle) -> Self {
        configure_style(&cc.egui_ctx);
        let (tx, rx) = mpsc::channel();
        let (config, load_error) = load_config();

        let mut app = Self {
            rt,
            tx,
            rx,
            tab: ActiveTab::Control,
            busy: false,
            online: false,
            draft_config: config.clone(),
            config,
            files: Vec::new(),
            selected_indices: BTreeSet::new(),
            last_clicked_index: None,
            progress_value: 0.0,
            progress_label: "Prêt".to_string(),
            log_text: String::new(),
            modal: None,
            discovery_open: false,
            include_all_ble: false,
            discovery_report: None,
        };

        app.append_log("Prêt. Utilisez « Rechercher des caméras » ou l’onglet Paramètres.");
        if let Some(err) = load_error {
            app.append_log(&format!("Erreur de configuration : {err}"));
            app.modal = Some(DialogModal {
                title: "Configuration non chargée".to_string(),
                body: format!(
                    "{err}\n\nLes paramètres concernés utilisent leurs valeurs par défaut."
                ),
                is_error: true,
            });
        }

        app
    }

    fn append_log(&mut self, message: &str) {
        let stamp = Local::now().format("%H:%M:%S");
        self.log_text.push_str(&format!("[{stamp}] {message}\n"));
        if self.log_text.len() > MAX_LOG_CHARS {
            let cut = self.log_text.len() - MAX_LOG_CHARS;
            let safe_cut = self.log_text[cut..]
                .find('\n')
                .map(|idx| cut + idx + 1)
                .unwrap_or(cut);
            self.log_text.drain(..safe_cut);
        }
    }

    fn drain_events(&mut self) {
        while let Ok(event) = self.rx.try_recv() {
            match event {
                AppEvent::Progress(val, desc) => {
                    self.progress_value = val.clamp(0.0, 100.0);
                    self.progress_label = desc;
                }
                AppEvent::Log(msg) => {
                    self.append_log(&msg);
                }
                AppEvent::Done(result) => {
                    self.busy = false;
                    match result {
                        JobResult::Files(rows) => {
                            self.online = true;
                            self.files = rows;
                            self.selected_indices.clear();
                            self.last_clicked_index = None;
                            self.progress_label = "Terminé".to_string();
                        }
                        JobResult::Status => {
                            self.online = true;
                            self.progress_label = "Terminé".to_string();
                            self.append_log("État reçu. La réponse brute est affichée ci-dessus.");
                        }
                        JobResult::Download { completed, total } => {
                            self.online = true;
                            self.progress_value = 100.0;
                            self.progress_label =
                                format!("{completed}/{total} fichiers enregistrés");
                        }
                        JobResult::Discovery(report) => {
                            if !report.network_cameras.is_empty() {
                                self.online = true;
                            }
                            self.progress_value = 100.0;
                            self.progress_label = format!(
                                "{} BLE · {} IP détectée(s)",
                                report.ble_devices.len(),
                                report.network_cameras.len()
                            );
                            self.discovery_report = Some(report);
                        }
                        JobResult::BleGattInspected {
                            mac,
                            service_uuid,
                            char_uuid,
                        } => {
                            if let Some(report) = &mut self.discovery_report {
                                if let Some(dev) =
                                    report.ble_devices.iter_mut().find(|d| d.mac_address == mac)
                                {
                                    dev.service_uuid = service_uuid.clone();
                                    dev.char_uuid = char_uuid.clone();
                                    dev.gatt_probed = true;
                                }
                            }
                            self.config.ble_mac_address = mac.clone();
                            self.config.ble_uuid_service = service_uuid.clone();
                            self.config.ble_uuid_char = char_uuid.clone();
                            self.draft_config = self.config.clone();
                            let _ = save_config(&self.config);
                            self.progress_label = "UUID GATT enregistrés".to_string();
                            self.append_log(&format!(
                                "BLE {mac} configuré : service={service_uuid}, char={char_uuid}"
                            ));
                        }
                        JobResult::Simple => {
                            self.online = true;
                            self.progress_label = "Terminé".to_string();
                        }
                    }
                }
                AppEvent::Error(err) => {
                    self.busy = false;
                    self.online = false;
                    self.progress_label = "Échec".to_string();
                    self.append_log(&format!("Erreur : {err}"));
                    self.modal = Some(DialogModal {
                        title: "Opération impossible".to_string(),
                        body: err,
                        is_error: true,
                    });
                }
            }
        }
    }

    fn start_job<F, Fut>(&mut self, ctx: &Context, label: &str, task: F)
    where
        F: FnOnce(Sender<AppEvent>, Context) -> Fut + Send + 'static,
        Fut: std::future::Future<Output = Result<JobResult, String>> + Send + 'static,
    {
        if self.busy {
            self.append_log("Une opération est déjà en cours.");
            return;
        }
        self.busy = true;
        self.progress_value = 0.0;
        self.progress_label = label.to_string();
        self.append_log(label);

        let tx = self.tx.clone();
        let ctx_clone = ctx.clone();
        self.rt.spawn(async move {
            let outcome = task(tx.clone(), ctx_clone.clone()).await;
            match outcome {
                Ok(res) => {
                    let _ = tx.send(AppEvent::Done(res));
                }
                Err(err) => {
                    let _ = tx.send(AppEvent::Error(err));
                }
            }
            ctx_clone.request_repaint();
        });
    }

    fn trigger_discovery(&mut self, ctx: &Context) {
        self.discovery_open = true;
        let include_all = self.include_all_ble;
        self.start_job(
            ctx,
            "Recherche des caméras TrailCam Go (BLE + Wi-Fi)...",
            move |tx, ctx_inner| async move {
                let report = run_full_discovery(include_all, |msg| {
                    let _ = tx.send(AppEvent::Log(msg));
                    ctx_inner.request_repaint();
                })
                .await?;
                Ok(JobResult::Discovery(report))
            },
        );
    }

    fn trigger_ble_gatt_inspect(&mut self, ctx: &Context, mac: String) {
        self.start_job(
            ctx,
            &format!("Inspection des services GATT de {mac}..."),
            move |_tx, _ctx_inner| async move {
                let (service_uuid, char_uuid) = inspect_ble_gatt_services(&mac).await?;
                Ok(JobResult::BleGattInspected {
                    mac,
                    service_uuid,
                    char_uuid,
                })
            },
        );
    }

    fn apply_ble_device(&mut self, dev: &DiscoveredBleCamera) {
        self.config.ble_mac_address = dev.mac_address.clone();
        if !dev.service_uuid.is_empty() {
            self.config.ble_uuid_service = dev.service_uuid.clone();
        }
        if !dev.char_uuid.is_empty() {
            self.config.ble_uuid_char = dev.char_uuid.clone();
        }
        self.draft_config = self.config.clone();
        let _ = save_config(&self.config);
        self.append_log(&format!(
            "Caméra BLE sélectionnée : {} ({})",
            dev.name, dev.mac_address
        ));
    }

    fn apply_network_camera(&mut self, cam: &DiscoveredNetworkCamera) {
        apply_network_camera_to_config(&mut self.config, cam);
        self.draft_config = self.config.clone();
        let _ = save_config(&self.config);
        self.online = true;
        self.append_log(&format!(
            "Profil réseau appliqué : {} ({})",
            cam.profile_name, cam.ip
        ));
        self.modal = Some(DialogModal {
            title: "Caméra configurée".to_string(),
            body: format!(
                "Les endpoints ({}) ont été enregistrés pour l'adresse {}.\n\nVous pouvez maintenant lister les fichiers ou ouvrir le direct.",
                cam.profile_name, cam.ip
            ),
            is_error: false,
        });
    }

    fn trigger_wake_wifi(&mut self, ctx: &Context) {
        let mac = self.config.ble_mac_address.trim().to_string();
        let service = self.config.ble_uuid_service.trim().to_string();
        let char_uuid = self.config.ble_uuid_char.trim().to_string();
        let hex = self.config.ble_wakeup_hex.trim().to_string();

        let fields = [&mac, &service, &char_uuid, &hex];
        if fields.iter().all(|f| f.is_empty()) {
            self.append_log(
                "BLE non configuré ; connectez-vous manuellement au Wi-Fi de la caméra.",
            );
            self.modal = Some(DialogModal {
                title: "Connexion Wi-Fi".to_string(),
                body: "Aucune trame Bluetooth n’est configurée.\n\nUtilisez « Rechercher des caméras » pour détecter l'appareil ou connectez-vous au réseau Wi-Fi de la caméra.".to_string(),
                is_error: false,
            });
            return;
        }

        if !fields.iter().all(|f| !f.is_empty()) {
            self.modal = Some(DialogModal {
                title: "Configuration BLE incomplète".to_string(),
                body: "Renseignez l’adresse MAC, les UUID du service et de la caractéristique, ainsi que la trame hexadécimale.".to_string(),
                is_error: true,
            });
            return;
        }

        self.start_job(
            ctx,
            "Réveil Bluetooth en cours",
            move |tx, ctx_inner| async move {
                send_ble_wakeup(&mac, &service, &char_uuid, &hex, |msg| {
                    let _ = tx.send(AppEvent::Log(msg));
                    ctx_inner.request_repaint();
                })
                .await?;
                Ok(JobResult::Simple)
            },
        );
    }

    fn trigger_check_status(&mut self, ctx: &Context) {
        let cfg = self.config.clone();
        self.start_job(
            ctx,
            "Lecture de l’état caméra",
            move |tx, ctx_inner| async move {
                let url = camera_url(
                    &cfg.cmd_get_status,
                    &cfg.camera_ip,
                    "CMD_GET_STATUS",
                    &HashMap::new(),
                )?;
                request_and_log(&url, &tx, &ctx_inner).await?;
                Ok(JobResult::Status)
            },
        );
    }

    fn trigger_take_photo(&mut self, ctx: &Context) {
        let cfg = self.config.clone();
        self.start_job(
            ctx,
            "Déclenchement de la photo",
            move |tx, ctx_inner| async move {
                let url = camera_url(
                    &cfg.cmd_take_photo,
                    &cfg.camera_ip,
                    "CMD_TAKE_PHOTO",
                    &HashMap::new(),
                )?;
                request_and_log(&url, &tx, &ctx_inner).await?;
                Ok(JobResult::Simple)
            },
        );
    }

    fn trigger_list_files(&mut self, ctx: &Context) {
        let cfg = self.config.clone();
        self.start_job(
            ctx,
            "Lecture de la carte SD",
            move |tx, ctx_inner| async move {
                let url = camera_url(
                    &cfg.cmd_list_files,
                    &cfg.camera_ip,
                    "CMD_LIST_FILES",
                    &HashMap::new(),
                )?;
                let body = request_and_log(&url, &tx, &ctx_inner).await?;
                let rows = parse_file_records(&body)?;
                if rows.len() >= MAX_FILES {
                    let _ = tx.send(AppEvent::Log(format!(
                        "Liste limitée aux {MAX_FILES} premières entrées."
                    )));
                    ctx_inner.request_repaint();
                }
                Ok(JobResult::Files(rows))
            },
        );
    }

    fn trigger_open_stream(&mut self) {
        match open_rtsp_stream(&self.config.rtsp_url) {
            Ok(log_msg) => {
                self.append_log(&log_msg);
                self.progress_label = "Flux ouvert dans le lecteur".to_string();
            }
            Err(err) => {
                self.append_log(&format!("Erreur lecteur : {err}"));
                self.modal = Some(DialogModal {
                    title: "Flux RTSP".to_string(),
                    body: err,
                    is_error: true,
                });
            }
        }
    }

    fn trigger_download_selected(&mut self, ctx: &Context) {
        let rows: Vec<FileRecord> = self
            .selected_indices
            .iter()
            .filter_map(|&idx| self.files.get(idx).cloned())
            .collect();

        if rows.is_empty() {
            self.modal = Some(DialogModal {
                title: "Sélection requise".to_string(),
                body: "Sélectionnez un ou plusieurs fichiers dans la liste.".to_string(),
                is_error: false,
            });
            return;
        }
        self.start_download_batch(ctx, rows);
    }

    fn trigger_download_all(&mut self, ctx: &Context) {
        self.start_download_batch(ctx, self.files.clone());
    }

    fn start_download_batch(&mut self, ctx: &Context, rows: Vec<FileRecord>) {
        let cfg = self.config.clone();
        let label = format!("Téléchargement de {} fichier(s)", rows.len());
        self.start_job(ctx, &label, move |tx, ctx_inner| async move {
            if rows.is_empty() {
                return Err(
                    "Aucun fichier à télécharger. Listez d’abord les fichiers de la caméra."
                        .to_string(),
                );
            }

            let client = build_http_client()?;
            let total = rows.len();
            for (index, row) in rows.iter().enumerate() {
                download_one(
                    &client,
                    &cfg,
                    row,
                    index,
                    total,
                    |pct, desc| {
                        let _ = tx.send(AppEvent::Progress(pct, desc));
                        ctx_inner.request_repaint();
                    },
                    |msg| {
                        let _ = tx.send(AppEvent::Log(msg));
                        ctx_inner.request_repaint();
                    },
                )
                .await?;
            }

            Ok(JobResult::Download {
                completed: total,
                total,
            })
        });
    }

    fn save_draft_settings(&mut self) {
        let cleaned = AppConfig {
            camera_ip: self.draft_config.camera_ip.trim().to_string(),
            cmd_list_files: self.draft_config.cmd_list_files.trim().to_string(),
            cmd_download_base: self.draft_config.cmd_download_base.trim().to_string(),
            cmd_take_photo: self.draft_config.cmd_take_photo.trim().to_string(),
            cmd_get_status: self.draft_config.cmd_get_status.trim().to_string(),
            rtsp_url: self.draft_config.rtsp_url.trim().to_string(),
            ble_mac_address: self.draft_config.ble_mac_address.trim().to_string(),
            ble_uuid_service: self.draft_config.ble_uuid_service.trim().to_string(),
            ble_uuid_char: self.draft_config.ble_uuid_char.trim().to_string(),
            ble_wakeup_hex: self.draft_config.ble_wakeup_hex.trim().to_string(),
        };

        match save_config(&cleaned) {
            Ok(()) => {
                self.config = cleaned.clone();
                self.draft_config = cleaned;
                let path = config_file_path();
                self.append_log(&format!("Paramètres enregistrés : {}", path.display()));
                self.modal = Some(DialogModal {
                    title: "Paramètres enregistrés".to_string(),
                    body: "Les réglages sont enregistrés et actifs immédiatement.".to_string(),
                    is_error: false,
                });
            }
            Err(err) => {
                self.append_log(&format!(
                    "Impossible d’enregistrer la configuration : {err}"
                ));
                self.modal = Some(DialogModal {
                    title: "Enregistrement impossible".to_string(),
                    body: format!(
                        "Impossible d’écrire le fichier de configuration :\n{}\n\n{err}",
                        config_file_path().display()
                    ),
                    is_error: true,
                });
            }
        }
    }
}

async fn request_and_log(
    url: &str,
    tx: &Sender<AppEvent>,
    ctx: &Context,
) -> Result<String, String> {
    let _ = tx.send(AppEvent::Log(format!("GET {url}")));
    ctx.request_repaint();

    let client = build_http_client()?;
    let (status, body, size) = http_get_limited(&client, url).await?;

    let excerpt: String = body.chars().take(12_000).collect();
    let suffix = if body.chars().count() > 12_000 {
        "\n… (réponse tronquée dans le journal)"
    } else {
        ""
    };

    let _ = tx.send(AppEvent::Log(format!(
        "Réponse HTTP {status}, {size} octets :\n{excerpt}{suffix}"
    )));
    ctx.request_repaint();

    if status >= 400 {
        return Err(format!("Erreur HTTP {status} sur {url}"));
    }
    Ok(body)
}

impl eframe::App for CameraApp {
    fn update(&mut self, ctx: &Context, _frame: &mut eframe::Frame) {
        self.drain_events();

        // Barre d'onglets supérieure (Pilotage / Paramètres)
        egui::TopBottomPanel::top("top_tabs")
            .frame(
                Frame::none()
                    .fill(colors::DEEP)
                    .inner_margin(Margin::symmetric(16.0, 8.0))
                    .stroke(Stroke::new(1.0, colors::LINE)),
            )
            .show(ctx, |ui| {
                ui.horizontal(|ui| {
                    tab_button(ui, &mut self.tab, ActiveTab::Control, "Pilotage");
                    tab_button(ui, &mut self.tab, ActiveTab::Settings, "Paramètres");

                    ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                        let scan_btn = Button::new(
                            RichText::new("Rechercher des caméras")
                                .size(13.0)
                                .color(colors::AMBER_TEXT)
                                .strong(),
                        )
                        .fill(colors::AMBER)
                        .min_size(Vec2::new(185.0, 32.0));

                        if ui.add_enabled(!self.busy, scan_btn).clicked() {
                            self.trigger_discovery(ctx);
                        }
                    });
                });
            });

        CentralPanel::default()
            .frame(
                Frame::none()
                    .fill(colors::BACKGROUND)
                    .inner_margin(Margin::symmetric(24.0, 20.0)),
            )
            .show(ctx, |ui| match self.tab {
                ActiveTab::Control => self.render_control_tab(ctx, ui),
                ActiveTab::Settings => self.render_settings_tab(ctx, ui),
            });

        // Fenêtre de découverte automatique des caméras TrailCam Go
        if self.discovery_open {
            self.render_discovery_window(ctx);
        }

        // Fenêtre modale d'information ou d'erreur
        if let Some(modal) = self.modal.clone() {
            egui::Window::new(&modal.title)
                .collapsible(false)
                .resizable(false)
                .anchor(Align2::CENTER_CENTER, Vec2::ZERO)
                .frame(
                    Frame::window(&ctx.style())
                        .fill(colors::SURFACE)
                        .stroke(Stroke::new(
                            1.0,
                            if modal.is_error {
                                colors::RED
                            } else {
                                colors::AMBER
                            },
                        ))
                        .inner_margin(Margin::same(18.0)),
                )
                .show(ctx, |ui| {
                    ui.set_max_width(440.0);
                    ui.label(RichText::new(&modal.body).color(colors::TEXT).size(13.5));
                    ui.add_space(16.0);
                    ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                        if ui
                            .add(
                                Button::new(RichText::new("OK").color(colors::AMBER_TEXT).strong())
                                    .fill(colors::AMBER)
                                    .min_size(Vec2::new(84.0, 32.0)),
                            )
                            .clicked()
                        {
                            self.modal = None;
                        }
                    });
                });
        }
    }
}

impl CameraApp {
    fn render_discovery_window(&mut self, ctx: &Context) {
        let mut is_open = self.discovery_open;
        let mut rescan_requested = false;
        let mut gatt_inspect_mac: Option<String> = None;
        let mut ble_to_apply: Option<DiscoveredBleCamera> = None;
        let mut net_to_apply: Option<DiscoveredNetworkCamera> = None;

        egui::Window::new("Détection automatique · Protocoles TrailCam Go")
            .open(&mut is_open)
            .collapsible(false)
            .resizable(true)
            .default_width(680.0)
            .default_height(500.0)
            .anchor(Align2::CENTER_CENTER, Vec2::ZERO)
            .frame(
                Frame::window(&ctx.style())
                    .fill(colors::SURFACE)
                    .stroke(Stroke::new(1.0, colors::AMBER))
                    .inner_margin(Margin::same(18.0)),
            )
            .show(ctx, |ui| {
                ui.horizontal(|ui| {
                    ui.checkbox(
                        &mut self.include_all_ble,
                        RichText::new("Afficher tous les appareils Bluetooth (sans filtre de nom)")
                            .color(colors::SECONDARY)
                            .size(12.5),
                    );
                    ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                        let btn = Button::new(
                            RichText::new(if self.busy {
                                "Recherche en cours..."
                            } else {
                                "Relancer le scan"
                            })
                            .color(colors::AMBER_TEXT)
                            .strong(),
                        )
                        .fill(colors::AMBER)
                        .min_size(Vec2::new(145.0, 30.0));

                        if ui.add_enabled(!self.busy, btn).clicked() {
                            rescan_requested = true;
                        }
                    });
                });

                ui.add_space(10.0);

                let Some(report) = &self.discovery_report else {
                    ui.label(
                        RichText::new("Analyse du Bluetooth et du réseau local en cours...")
                            .color(colors::SECONDARY),
                    );
                    return;
                };

                Frame::none()
                    .fill(colors::RAISED)
                    .inner_margin(Margin::symmetric(12.0, 8.0))
                    .show(ui, |ui| {
                        ui.horizontal(|ui| {
                            ui.label(
                                RichText::new("Wi-Fi actif :")
                                    .strong()
                                    .color(colors::SECONDARY),
                            );
                            let ssid_label = report
                                .wifi_ssid
                                .as_deref()
                                .unwrap_or("Non connecté à un point d'accès Wi-Fi");
                            ui.label(RichText::new(ssid_label).color(colors::TEXT));
                        });
                    });

                ui.add_space(12.0);

                ScrollArea::vertical()
                    .max_height(360.0)
                    .show(ui, |ui| {
                        ui.label(
                            RichText::new(format!(
                                "1. Caméras Wi-Fi / IP détectées ({})",
                                report.network_cameras.len()
                            ))
                            .size(14.0)
                            .strong()
                            .color(colors::TEXT),
                        );
                        ui.add_space(6.0);

                        if report.network_cameras.is_empty() {
                            ui.label(
                                RichText::new(
                                    "Aucune caméra IP détectée (connectez-vous au Wi-Fi TrailCam_XXXX ou réveillez-la via BLE).",
                                )
                                .size(12.5)
                                .color(colors::MUTED),
                            );
                        } else {
                            for cam in &report.network_cameras {
                                Frame::none()
                                    .fill(colors::DEEP)
                                    .stroke(Stroke::new(1.0, colors::LINE))
                                    .inner_margin(Margin::same(10.0))
                                    .show(ui, |ui| {
                                        ui.horizontal(|ui| {
                                            ui.vertical(|ui| {
                                                ui.label(
                                                    RichText::new(format!(
                                                        "{} — {}",
                                                        cam.ip, cam.profile_name
                                                    ))
                                                    .strong()
                                                    .color(colors::GREEN),
                                                );
                                                ui.label(
                                                    RichText::new(format!(
                                                        "Liste : {}  |  Direct : {}",
                                                        cam.cmd_list_files, cam.rtsp_url
                                                    ))
                                                    .size(11.5)
                                                    .color(colors::SECONDARY),
                                                );
                                            });

                                            ui.with_layout(
                                                Layout::right_to_left(Align::Center),
                                                |ui| {
                                                    if ui
                                                        .add(
                                                            Button::new(
                                                                RichText::new("Utiliser cette caméra")
                                                                    .color(colors::AMBER_TEXT)
                                                                    .strong(),
                                                            )
                                                            .fill(colors::AMBER),
                                                        )
                                                        .clicked()
                                                    {
                                                        net_to_apply = Some(cam.clone());
                                                    }
                                                },
                                            );
                                        });
                                    });
                                ui.add_space(6.0);
                            }
                        }

                        ui.add_space(12.0);

                        ui.label(
                            RichText::new(format!(
                                "2. Caméras Bluetooth Low Energy détectées ({})",
                                report.ble_devices.len()
                            ))
                            .size(14.0)
                            .strong()
                            .color(colors::TEXT),
                        );
                        ui.add_space(6.0);

                        if let Some(warn) = &report.ble_warning {
                            ui.label(RichText::new(warn).size(12.0).color(colors::RED));
                        } else if report.ble_devices.is_empty() {
                            ui.label(
                                RichText::new("Aucun périphérique BLE TrailCam détecté à portée.")
                                    .size(12.5)
                                    .color(colors::MUTED),
                            );
                        } else {
                            for dev in &report.ble_devices {
                                Frame::none()
                                    .fill(colors::DEEP)
                                    .stroke(Stroke::new(
                                        1.0,
                                        if dev.is_likely_trailcam {
                                            colors::AMBER
                                        } else {
                                            colors::LINE
                                        },
                                    ))
                                    .inner_margin(Margin::same(10.0))
                                    .show(ui, |ui| {
                                        ui.horizontal(|ui| {
                                            ui.vertical(|ui| {
                                                let rssi_str = dev
                                                    .rssi
                                                    .map(|r| format!("{r} dBm"))
                                                    .unwrap_or_else(|| "—".to_string());
                                                ui.label(
                                                    RichText::new(format!(
                                                        "{}  ({})  ·  Signal : {}",
                                                        dev.name, dev.mac_address, rssi_str
                                                    ))
                                                    .strong()
                                                    .color(colors::TEXT),
                                                );
                                                let svc_info = if dev.service_uuid.is_empty() {
                                                    "Service GATT non annoncé (cliquez sur Détecter UUID)".to_string()
                                                } else if dev.char_uuid.is_empty() {
                                                    format!("Service : {}", dev.service_uuid)
                                                } else {
                                                    format!(
                                                        "Service : {} | Char : {}",
                                                        dev.service_uuid, dev.char_uuid
                                                    )
                                                };
                                                ui.label(
                                                    RichText::new(svc_info)
                                                        .size(11.5)
                                                        .color(colors::SECONDARY),
                                                );
                                            });

                                            ui.with_layout(
                                                Layout::right_to_left(Align::Center),
                                                |ui| {
                                                    if ui
                                                        .add(Button::new("Sélectionner MAC"))
                                                        .clicked()
                                                    {
                                                        ble_to_apply = Some(dev.clone());
                                                    }
                                                    if ui
                                                        .add_enabled(
                                                            !self.busy,
                                                            Button::new("Détecter UUID GATT"),
                                                        )
                                                        .clicked()
                                                    {
                                                        gatt_inspect_mac =
                                                            Some(dev.mac_address.clone());
                                                    }
                                                },
                                            );
                                        });
                                    });
                                ui.add_space(6.0);
                            }
                        }
                    });
            });

        self.discovery_open = is_open;

        if rescan_requested {
            self.trigger_discovery(ctx);
        }
        if let Some(mac) = gatt_inspect_mac {
            self.trigger_ble_gatt_inspect(ctx, mac);
        }
        if let Some(dev) = ble_to_apply {
            self.apply_ble_device(&dev);
        }
        if let Some(cam) = net_to_apply {
            self.apply_network_camera(&cam);
            self.discovery_open = false;
        }
    }

    fn render_control_tab(&mut self, ctx: &Context, ui: &mut egui::Ui) {
        ui.horizontal(|ui| {
            ui.vertical(|ui| {
                ui.label(RichText::new(APP_TITLE).size(24.0).color(colors::TEXT));
                ui.label(
                    RichText::new("Connexion locale · Photos et vidéos")
                        .size(13.0)
                        .color(colors::SECONDARY),
                );
            });

            ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                Frame::none()
                    .fill(colors::RAISED)
                    .rounding(Rounding::same(4.0))
                    .inner_margin(Margin::symmetric(12.0, 7.0))
                    .show(ui, |ui| {
                        ui.horizontal(|ui| {
                            let (rect, _) =
                                ui.allocate_exact_size(Vec2::new(8.0, 8.0), Sense::hover());
                            let dot_color = if self.online {
                                colors::GREEN
                            } else {
                                colors::MUTED
                            };
                            ui.painter().circle_filled(rect.center(), 4.0, dot_color);
                            let status_txt = if self.online {
                                "Connectée"
                            } else {
                                "Hors ligne"
                            };
                            ui.label(
                                RichText::new(status_txt)
                                    .size(12.0)
                                    .color(colors::SECONDARY),
                            );
                        });
                    });
            });
        });

        ui.add_space(14.0);

        draw_camera_scene(ui);

        ui.add_space(16.0);

        let col_width = ((ui.available_width() - 36.0) / 4.0).max(160.0);
        Grid::new("actions_grid")
            .num_columns(4)
            .spacing([12.0, 10.0])
            .show(ui, |ui| {
                if action_button(
                    ui,
                    col_width,
                    "0. Rechercher caméras",
                    "Scan BLE & Wi-Fi TrailCam Go",
                    false,
                    !self.busy,
                ) {
                    self.trigger_discovery(ctx);
                }
                if action_button(
                    ui,
                    col_width,
                    "1. Réveiller le Wi-Fi",
                    "Bluetooth ou connexion manuelle",
                    false,
                    !self.busy,
                ) {
                    self.trigger_wake_wifi(ctx);
                }
                if action_button(
                    ui,
                    col_width,
                    "2. Tester / état",
                    "Lire la réponse de la caméra",
                    false,
                    !self.busy,
                ) {
                    self.trigger_check_status(ctx);
                }
                if action_button(
                    ui,
                    col_width,
                    "3. Voir le direct",
                    "Ouvrir avec VLC ou FFplay",
                    false,
                    true,
                ) {
                    self.trigger_open_stream();
                }
                ui.end_row();

                if action_button(
                    ui,
                    col_width,
                    "Prendre une photo",
                    "Déclencher à distance",
                    false,
                    !self.busy,
                ) {
                    self.trigger_take_photo(ctx);
                }
                if action_button(
                    ui,
                    col_width,
                    "4. Lister les fichiers",
                    "Photos et vidéos de la carte SD",
                    false,
                    !self.busy,
                ) {
                    self.trigger_list_files(ctx);
                }
                if action_button(
                    ui,
                    col_width,
                    "5. Télécharger sélection",
                    "Enregistrer dans captures_camera",
                    true,
                    !self.busy,
                ) {
                    self.trigger_download_selected(ctx);
                }
                if action_button(
                    ui,
                    col_width,
                    "Tout télécharger",
                    "Récupérer la liste complète",
                    false,
                    !self.busy,
                ) {
                    self.trigger_download_all(ctx);
                }
                ui.end_row();
            });

        ui.add_space(14.0);

        ui.horizontal(|ui| {
            ui.label(
                RichText::new("Fichiers de la caméra")
                    .size(14.5)
                    .strong()
                    .color(colors::TEXT),
            );
            ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                let count_text = match self.files.len() {
                    0 => "Aucun fichier listé".to_string(),
                    1 => "1 fichier".to_string(),
                    n => format!("{n} fichiers"),
                };
                ui.label(RichText::new(count_text).size(12.0).color(colors::MUTED));
            });
        });

        ui.add_space(6.0);

        let table_height = (ui.available_height() - 205.0).max(150.0);
        Frame::none()
            .fill(colors::SURFACE)
            .stroke(Stroke::new(1.0, colors::LINE))
            .show(ui, |ui| {
                ui.set_min_height(table_height);
                ui.set_max_height(table_height);

                Frame::none()
                    .fill(colors::RAISED)
                    .inner_margin(Margin::symmetric(10.0, 7.0))
                    .show(ui, |ui| {
                        ui.horizontal(|ui| {
                            let w = ui.available_width();
                            ui.allocate_ui_with_layout(
                                Vec2::new((w - 220.0).max(200.0), 18.0),
                                Layout::left_to_right(Align::Center),
                                |ui| {
                                    ui.label(
                                        RichText::new("Nom")
                                            .size(12.0)
                                            .strong()
                                            .color(colors::SECONDARY),
                                    );
                                },
                            );
                            ui.allocate_ui_with_layout(
                                Vec2::new(100.0, 18.0),
                                Layout::left_to_right(Align::Center),
                                |ui| {
                                    ui.label(
                                        RichText::new("Type")
                                            .size(12.0)
                                            .strong()
                                            .color(colors::SECONDARY),
                                    );
                                },
                            );
                            ui.allocate_ui_with_layout(
                                Vec2::new(100.0, 18.0),
                                Layout::right_to_left(Align::Center),
                                |ui| {
                                    ui.label(
                                        RichText::new("Taille")
                                            .size(12.0)
                                            .strong()
                                            .color(colors::SECONDARY),
                                    );
                                },
                            );
                        });
                    });

                let mut double_clicked_row = false;
                ScrollArea::vertical()
                    .id_salt("files_scroll")
                    .auto_shrink([false, false])
                    .show(ui, |ui| {
                        let modifiers = ui.input(|i| i.modifiers);
                        for idx in 0..self.files.len() {
                            let row = &self.files[idx];
                            let is_selected = self.selected_indices.contains(&idx);
                            let bg = if is_selected {
                                colors::AMBER_DARK
                            } else {
                                colors::SURFACE
                            };

                            let row_resp = Frame::none()
                                .fill(bg)
                                .inner_margin(Margin::symmetric(10.0, 6.0))
                                .show(ui, |ui| {
                                    ui.horizontal(|ui| {
                                        let w = ui.available_width();
                                        ui.allocate_ui_with_layout(
                                            Vec2::new((w - 220.0).max(200.0), 18.0),
                                            Layout::left_to_right(Align::Center),
                                            |ui| {
                                                ui.label(
                                                    RichText::new(&row.name)
                                                        .size(13.0)
                                                        .color(colors::TEXT),
                                                );
                                            },
                                        );
                                        ui.allocate_ui_with_layout(
                                            Vec2::new(100.0, 18.0),
                                            Layout::left_to_right(Align::Center),
                                            |ui| {
                                                ui.label(
                                                    RichText::new(&row.kind)
                                                        .size(13.0)
                                                        .color(colors::SECONDARY),
                                                );
                                            },
                                        );
                                        ui.allocate_ui_with_layout(
                                            Vec2::new(100.0, 18.0),
                                            Layout::right_to_left(Align::Center),
                                            |ui| {
                                                ui.label(
                                                    RichText::new(format_size(row.size))
                                                        .size(13.0)
                                                        .color(colors::SECONDARY),
                                                );
                                            },
                                        );
                                    });
                                })
                                .response
                                .interact(Sense::click());

                            if row_resp.clicked() {
                                if modifiers.shift {
                                    if let Some(anchor) = self.last_clicked_index {
                                        let (start, end) = if anchor <= idx {
                                            (anchor, idx)
                                        } else {
                                            (idx, anchor)
                                        };
                                        if !modifiers.ctrl && !modifiers.command {
                                            self.selected_indices.clear();
                                        }
                                        for i in start..=end {
                                            self.selected_indices.insert(i);
                                        }
                                    } else {
                                        self.selected_indices.insert(idx);
                                    }
                                } else if modifiers.ctrl || modifiers.command {
                                    if !self.selected_indices.remove(&idx) {
                                        self.selected_indices.insert(idx);
                                    }
                                } else {
                                    self.selected_indices.clear();
                                    self.selected_indices.insert(idx);
                                }
                                self.last_clicked_index = Some(idx);
                            }

                            if row_resp.double_clicked() {
                                self.selected_indices.clear();
                                self.selected_indices.insert(idx);
                                double_clicked_row = true;
                            }
                        }
                    });

                if double_clicked_row && !self.busy {
                    self.trigger_download_selected(ctx);
                }
            });

        ui.add_space(12.0);

        ui.horizontal(|ui| {
            let bar_width = (ui.available_width() - 210.0).max(160.0);
            ui.add_sized(
                [bar_width, 14.0],
                ProgressBar::new(self.progress_value / 100.0).fill(colors::AMBER),
            );
            ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                ui.label(
                    RichText::new(&self.progress_label)
                        .size(12.0)
                        .color(colors::MUTED),
                );
            });
        });

        ui.add_space(10.0);

        ui.label(
            RichText::new("Journal de liaison")
                .size(14.5)
                .strong()
                .color(colors::TEXT),
        );
        ui.add_space(6.0);

        Frame::none()
            .fill(colors::DEEP)
            .stroke(Stroke::new(1.0, colors::LINE))
            .inner_margin(Margin::same(8.0))
            .show(ui, |ui| {
                ScrollArea::vertical()
                    .id_salt("log_scroll")
                    .stick_to_bottom(true)
                    .max_height(ui.available_height())
                    .show(ui, |ui| {
                        ui.add(
                            TextEdit::multiline(&mut self.log_text.as_str())
                                .font(FontId::new(12.0, FontFamily::Monospace))
                                .text_color(colors::SECONDARY)
                                .frame(false)
                                .desired_width(f32::INFINITY),
                        );
                    });
            });
    }

    fn render_settings_tab(&mut self, ctx: &Context, ui: &mut egui::Ui) {
        ui.horizontal(|ui| {
            ui.vertical(|ui| {
                ui.label(
                    RichText::new("Paramètres caméra")
                        .size(24.0)
                        .color(colors::TEXT),
                );
                ui.label(
                    RichText::new(
                        "Modifiez les adresses et commandes ou lancez la détection automatique TrailCam Go.",
                    )
                    .size(13.0)
                    .color(colors::SECONDARY),
                );
            });

            ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                if ui
                    .add_enabled(!self.busy, Button::new("Détection automatique"))
                    .clicked()
                {
                    self.trigger_discovery(ctx);
                }
            });
        });

        ui.add_space(18.0);

        ui.columns(2, |cols| {
            Frame::none()
                .fill(colors::SURFACE)
                .stroke(Stroke::new(1.0, colors::LINE))
                .inner_margin(Margin::same(16.0))
                .show(&mut cols[0], |ui| {
                    ui.label(
                        RichText::new("Réseau et commandes HTTP")
                            .size(14.5)
                            .strong()
                            .color(colors::TEXT),
                    );
                    ui.add_space(10.0);

                    setting_input(
                        ui,
                        "CAMERA_IP — Adresse IP ou nom d’hôte",
                        &mut self.draft_config.camera_ip,
                    );
                    setting_input(
                        ui,
                        "CMD_GET_STATUS — Endpoint état caméra",
                        &mut self.draft_config.cmd_get_status,
                    );
                    setting_input(
                        ui,
                        "CMD_LIST_FILES — Endpoint liste des fichiers",
                        &mut self.draft_config.cmd_list_files,
                    );
                    setting_input(
                        ui,
                        "CMD_DOWNLOAD_BASE — Base de téléchargement",
                        &mut self.draft_config.cmd_download_base,
                    );
                    setting_input(
                        ui,
                        "CMD_TAKE_PHOTO — Endpoint prise de photo",
                        &mut self.draft_config.cmd_take_photo,
                    );
                    setting_input(
                        ui,
                        "RTSP_URL — URL du flux vidéo RTSP",
                        &mut self.draft_config.rtsp_url,
                    );
                });

            Frame::none()
                .fill(colors::SURFACE)
                .stroke(Stroke::new(1.0, colors::LINE))
                .inner_margin(Margin::same(16.0))
                .show(&mut cols[1], |ui| {
                    ui.label(
                        RichText::new("Réveil Bluetooth")
                            .size(14.5)
                            .strong()
                            .color(colors::TEXT),
                    );
                    ui.add_space(10.0);

                    setting_input(
                        ui,
                        "BLE_MAC_ADDRESS — Adresse MAC BLE",
                        &mut self.draft_config.ble_mac_address,
                    );
                    setting_input(
                        ui,
                        "BLE_UUID_SERVICE — UUID du service",
                        &mut self.draft_config.ble_uuid_service,
                    );
                    setting_input(
                        ui,
                        "BLE_UUID_CHAR — UUID de la caractéristique",
                        &mut self.draft_config.ble_uuid_char,
                    );
                    setting_input(
                        ui,
                        "BLE_WAKEUP_HEX — Trame hexadécimale",
                        &mut self.draft_config.ble_wakeup_hex,
                    );
                });
        });

        ui.add_space(16.0);
        ui.label(
            RichText::new(format!(
                "Fichier de configuration : {}",
                config_file_path().display()
            ))
            .size(12.0)
            .color(colors::MUTED),
        );

        ui.add_space(10.0);
        ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
            let save_btn = Button::new(
                RichText::new("Enregistrer les paramètres")
                    .size(13.5)
                    .strong()
                    .color(colors::AMBER_TEXT),
            )
            .fill(colors::AMBER)
            .min_size(Vec2::new(210.0, 36.0));

            if ui.add(save_btn).clicked() {
                self.save_draft_settings();
            }
        });
    }
}

fn tab_button(ui: &mut egui::Ui, active: &mut ActiveTab, target: ActiveTab, label: &str) {
    let selected = *active == target;
    let fill = if selected {
        colors::RAISED
    } else {
        colors::SURFACE
    };
    let text_color = if selected {
        colors::TEXT
    } else {
        colors::SECONDARY
    };

    let btn = Button::new(RichText::new(label).size(13.5).color(text_color))
        .fill(fill)
        .min_size(Vec2::new(110.0, 32.0));

    if ui.add(btn).clicked() {
        *active = target;
    }
}

fn action_button(
    ui: &mut egui::Ui,
    width: f32,
    title: &str,
    subtitle: &str,
    accent: bool,
    enabled: bool,
) -> bool {
    let mut clicked = false;
    ui.vertical(|ui| {
        ui.set_width(width);
        let (fill, fg) = if accent {
            (colors::AMBER, colors::AMBER_TEXT)
        } else {
            (colors::RAISED, colors::TEXT)
        };

        let mut text = RichText::new(title).size(13.0).color(fg);
        if accent {
            text = text.strong();
        }

        let btn = Button::new(text)
            .fill(fill)
            .min_size(Vec2::new(width, 36.0));

        if ui.add_enabled(enabled, btn).clicked() {
            clicked = true;
        }
        ui.add_space(3.0);
        ui.label(RichText::new(subtitle).size(11.5).color(colors::MUTED));
    });
    clicked
}

fn setting_input(ui: &mut egui::Ui, label: &str, value: &mut String) {
    ui.label(RichText::new(label).size(12.0).color(colors::MUTED));
    ui.add_space(3.0);
    ui.add(
        TextEdit::singleline(value)
            .desired_width(f32::INFINITY)
            .margin(Margin::symmetric(8.0, 6.0)),
    );
    ui.add_space(8.0);
}

fn draw_camera_scene(ui: &mut egui::Ui) {
    let width = ui.available_width();
    let height = 144.0;
    let (rect, _) = ui.allocate_exact_size(Vec2::new(width, height), Sense::hover());
    let painter = ui.painter_at(rect);

    painter.rect_filled(rect, Rounding::ZERO, colors::DEEP);
    painter.rect_stroke(rect, Rounding::ZERO, Stroke::new(1.0, colors::LINE));

    let x0 = rect.min.x;
    let y0 = rect.min.y;
    let horizon = y0 + 111.0;

    painter.line_segment(
        [Pos2::new(x0, horizon), Pos2::new(x0 + width, horizon)],
        Stroke::new(1.0, Color32::from_rgb(0x34, 0x33, 0x2f)),
    );

    let ridge_points = [
        Pos2::new(x0, horizon),
        Pos2::new(x0 + 62.0, y0 + 70.0),
        Pos2::new(x0 + 116.0, horizon),
        Pos2::new(x0 + 176.0, y0 + 82.0),
        Pos2::new(x0 + 236.0, horizon),
        Pos2::new(x0 + 300.0, y0 + 62.0),
        Pos2::new(x0 + 360.0, horizon),
        Pos2::new(x0 + 428.0, y0 + 78.0),
        Pos2::new(x0 + 492.0, horizon),
        Pos2::new(x0 + 560.0, y0 + 67.0),
        Pos2::new(x0 + 626.0, horizon),
        Pos2::new(x0 + 694.0, y0 + 84.0),
        Pos2::new(x0 + 750.0, horizon),
        Pos2::new(x0 + width, y0 + 76.0),
        Pos2::new(x0 + width, y0 + height),
        Pos2::new(x0, y0 + height),
    ];
    painter.add(egui::Shape::convex_polygon(
        ridge_points.to_vec(),
        Color32::from_rgb(0x19, 0x1a, 0x19),
        Stroke::NONE,
    ));

    painter.circle_filled(Pos2::new(x0 + width - 86.0, y0 + 31.0), 9.0, colors::AMBER);

    painter.text(
        Pos2::new(x0 + 28.0, y0 + 29.0),
        Align2::LEFT_CENTER,
        "Veille de la caméra",
        FontId::proportional(19.0),
        colors::TEXT,
    );
    painter.text(
        Pos2::new(x0 + 28.0, y0 + 54.0),
        Align2::LEFT_CENTER,
        "Connectez-vous au Wi-Fi de l’appareil pour accéder aux captures",
        FontId::proportional(12.5),
        colors::SECONDARY,
    );
    painter.text(
        Pos2::new(x0 + width - 28.0, y0 + 128.0),
        Align2::RIGHT_CENTER,
        "LIAISON LOCALE",
        FontId::monospace(10.5),
        colors::MUTED,
    );

    let cam_x = x0 + width - 190.0;
    let outline = Stroke::new(1.0, Color32::from_rgb(0x55, 0x50, 0x44));
    painter.rect(
        Rect::from_min_max(
            Pos2::new(cam_x, y0 + 72.0),
            Pos2::new(cam_x + 76.0, y0 + 100.0),
        ),
        Rounding::ZERO,
        Color32::from_rgb(0x27, 0x27, 0x25),
        outline,
    );
    painter.rect(
        Rect::from_min_max(
            Pos2::new(cam_x + 11.0, y0 + 61.0),
            Pos2::new(cam_x + 65.0, y0 + 69.0),
        ),
        Rounding::ZERO,
        Color32::from_rgb(0x34, 0x32, 0x2c),
        outline,
    );
    painter.circle(
        Pos2::new(cam_x + 60.5, y0 + 87.5),
        8.5,
        Color32::from_rgb(0x15, 0x15, 0x16),
        Stroke::new(1.0, colors::AMBER),
    );
    painter.circle_filled(Pos2::new(cam_x + 60.5, y0 + 87.5), 3.5, colors::AMBER);
    painter.line_segment(
        [
            Pos2::new(cam_x + 38.0, y0 + 100.0),
            Pos2::new(cam_x + 38.0, y0 + 111.0),
        ],
        Stroke::new(2.0, Color32::from_rgb(0x55, 0x50, 0x44)),
    );
}

fn configure_style(ctx: &Context) {
    let mut visuals = egui::Visuals::dark();
    visuals.window_fill = colors::SURFACE;
    visuals.panel_fill = colors::BACKGROUND;
    visuals.faint_bg_color = colors::SURFACE;
    visuals.extreme_bg_color = colors::DEEP;
    visuals.widgets.noninteractive.bg_fill = colors::SURFACE;
    visuals.widgets.noninteractive.fg_stroke = Stroke::new(1.0, colors::TEXT);
    visuals.widgets.noninteractive.bg_stroke = Stroke::new(1.0, colors::LINE);
    visuals.widgets.inactive.bg_fill = colors::RAISED;
    visuals.widgets.inactive.fg_stroke = Stroke::new(1.0, colors::TEXT);
    visuals.widgets.inactive.bg_stroke = Stroke::new(1.0, colors::LINE);
    visuals.widgets.hovered.bg_fill = Color32::from_rgb(0x30, 0x30, 0x33);
    visuals.widgets.hovered.fg_stroke = Stroke::new(1.0, colors::TEXT);
    visuals.widgets.active.bg_fill = colors::LINE;
    visuals.selection.bg_fill = colors::AMBER_DARK;
    visuals.selection.stroke = Stroke::new(1.0, colors::AMBER);
    ctx.set_visuals(visuals);
}
