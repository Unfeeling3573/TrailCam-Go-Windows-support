use crate::config::AppConfig;
use btleplug::api::{Central, CharPropFlags, Manager as _, Peripheral as _, ScanFilter};
use btleplug::platform::Manager;
use reqwest::Client;
use std::collections::{BTreeMap, BTreeSet};
use std::net::{IpAddr, Ipv4Addr};
use std::process::Command;
use std::time::Duration;
use tokio::net::{TcpStream, UdpSocket};
use tokio::task::JoinSet;
use tokio::time::{sleep, timeout};

/// Préfixes de noms BLE et Wi-Fi utilisés par les caméras compatibles TrailCam Go
const TRAILCAM_NAME_PREFIXES: &[&str] = &[
    "trailcam", "kjk", "tc_", "tc-", "hunting", "wificam", "xlink", "xtu", "maxdone", "mrscret",
    "wildlife",
];

/// Préfixes UUID 16-bit des services GATT UART utilisés pour le réveil Wi-Fi
const KNOWN_WAKEUP_SERVICE_PREFIXES: &[&str] = &["0000ffe0", "0000fff0", "0000ae00", "0000ae30"];

/// Adresses IP par défaut des points d'accès Wi-Fi de caméras de chasse
const CANDIDATE_CAMERA_IPS: &[Ipv4Addr] = &[
    Ipv4Addr::new(192, 168, 1, 1),
    Ipv4Addr::new(192, 168, 43, 1),
    Ipv4Addr::new(192, 168, 100, 1),
    Ipv4Addr::new(192, 168, 8, 1),
    Ipv4Addr::new(192, 168, 254, 1),
    Ipv4Addr::new(192, 168, 0, 1),
];

#[derive(Debug, Clone)]
pub struct DiscoveredBleCamera {
    pub name: String,
    pub mac_address: String,
    pub rssi: Option<i16>,
    pub is_likely_trailcam: bool,
    pub service_uuid: String,
    pub char_uuid: String,
    pub gatt_probed: bool,
}

#[derive(Debug, Clone)]
pub struct DiscoveredNetworkCamera {
    pub ip: String,
    pub http_port: u16,
    pub rtsp_open: bool,
    pub profile_name: String,
    pub cmd_get_status: String,
    pub cmd_list_files: String,
    pub cmd_download_base: String,
    pub cmd_take_photo: String,
    pub rtsp_url: String,
}

#[derive(Debug, Clone, Default)]
pub struct DiscoveryReport {
    pub wifi_ssid: Option<String>,
    pub ble_devices: Vec<DiscoveredBleCamera>,
    pub network_cameras: Vec<DiscoveredNetworkCamera>,
    pub ble_warning: Option<String>,
}

fn is_trailcam_name(name: &str) -> bool {
    let lower = name.trim().to_ascii_lowercase();
    if lower.is_empty() {
        return false;
    }
    TRAILCAM_NAME_PREFIXES
        .iter()
        .any(|prefix| lower.starts_with(prefix) || lower.contains("trailcam"))
}

fn has_known_wakeup_uuid(uuids: &[String]) -> bool {
    uuids.iter().any(|u| {
        let lower = u.to_ascii_lowercase();
        KNOWN_WAKEUP_SERVICE_PREFIXES
            .iter()
            .any(|prefix| lower.starts_with(prefix))
    })
}

/// Détecte le SSID Wi-Fi actuellement connecté sur la machine.
pub fn detect_connected_wifi_ssid() -> Option<String> {
    #[cfg(target_os = "windows")]
    {
        use std::os::windows::process::CommandExt;
        const CREATE_NO_WINDOW: u32 = 0x0800_0000;

        let output = Command::new("netsh")
            .args(["wlan", "show", "interfaces"])
            .creation_flags(CREATE_NO_WINDOW)
            .output()
            .ok()?;

        let text = String::from_utf8_lossy(&output.stdout);
        for line in text.lines() {
            let trimmed = line.trim();
            if trimmed.starts_with("SSID") && !trimmed.starts_with("BSSID") {
                if let Some((_, val)) = trimmed.split_once(':') {
                    let ssid = val.trim();
                    if !ssid.is_empty() {
                        return Some(ssid.to_string());
                    }
                }
            }
        }
    }

    #[cfg(target_os = "linux")]
    {
        if let Ok(out) = Command::new("iwgetid").arg("-r").output() {
            let ssid = String::from_utf8_lossy(&out.stdout).trim().to_string();
            if !ssid.is_empty() {
                return Some(ssid);
            }
        }
        if let Ok(out) = Command::new("nmcli")
            .args(["-t", "-f", "ACTIVE,SSID", "dev", "wifi"])
            .output()
        {
            let text = String::from_utf8_lossy(&out.stdout);
            for line in text.lines() {
                if let Some(ssid) = line.strip_prefix("yes:") {
                    if !ssid.trim().is_empty() {
                        return Some(ssid.trim().to_string());
                    }
                }
            }
        }
    }

    None
}

/// Lance une découverte complète (Wi-Fi / IP / UDP + Bluetooth BLE) selon les protocoles TrailCam Go.
pub async fn run_full_discovery<L>(
    include_all_ble: bool,
    mut on_log: L,
) -> Result<DiscoveryReport, String>
where
    L: FnMut(String),
{
    let ssid = detect_connected_wifi_ssid();
    if let Some(ref s) = ssid {
        on_log(format!("Réseau Wi-Fi actif détecté : {s}"));
    } else {
        on_log("Aucun SSID Wi-Fi actif détecté (ou interface Ethernet).".to_string());
    }

    on_log("Sondage réseau (IP caméras TrailCam Go + UDP broadcast)...".to_string());
    let network_cameras = scan_network_cameras().await;
    on_log(format!(
        "{} caméra(s) détectée(s) sur le réseau IP.",
        network_cameras.len()
    ));

    on_log("Scan Bluetooth Low Energy (4 s)...".to_string());
    let (ble_devices, ble_warning) = match scan_ble_cameras(include_all_ble).await {
        Ok(list) => {
            on_log(format!("{} périphérique(s) BLE détecté(s).", list.len()));
            (list, None)
        }
        Err(err) => {
            on_log(format!("Scan BLE ignoré : {err}"));
            (Vec::new(), Some(err))
        }
    };

    Ok(DiscoveryReport {
        wifi_ssid: ssid,
        ble_devices,
        network_cameras,
        ble_warning,
    })
}

/// Scanne les périphériques BLE à proximité et identifie les caméras TrailCam Go.
async fn scan_ble_cameras(include_all: bool) -> Result<Vec<DiscoveredBleCamera>, String> {
    let manager = Manager::new()
        .await
        .map_err(|e| format!("Adaptateur Bluetooth indisponible : {e}"))?;
    let adapters = manager
        .adapters()
        .await
        .map_err(|e| format!("Erreur adaptateur BLE : {e}"))?;
    let adapter = adapters
        .into_iter()
        .next()
        .ok_or_else(|| "Aucun adaptateur Bluetooth détecté.".to_string())?;

    adapter
        .start_scan(ScanFilter::default())
        .await
        .map_err(|e| format!("Impossible de démarrer le scan BLE : {e}"))?;

    sleep(Duration::from_secs(4)).await;

    let peripherals = adapter
        .peripherals()
        .await
        .map_err(|e| format!("Erreur lecture périphériques BLE : {e}"))?;

    let _ = adapter.stop_scan().await;

    let mut found = Vec::new();
    for p in peripherals {
        let mac = p.address().to_string();
        let props = p.properties().await.ok().flatten();

        let (raw_name, rssi, services) = if let Some(pr) = props {
            let svcs: Vec<String> = pr.services.iter().map(|u| u.to_string()).collect();
            (pr.local_name.unwrap_or_default(), pr.rssi, svcs)
        } else {
            (String::new(), None, Vec::new())
        };

        let likely = is_trailcam_name(&raw_name) || has_known_wakeup_uuid(&services);
        if !include_all && !likely {
            continue;
        }

        let display_name = if raw_name.trim().is_empty() {
            "Appareil BLE sans nom".to_string()
        } else {
            raw_name.trim().to_string()
        };

        let advertised_service = services
            .iter()
            .find(|u| {
                let l = u.to_ascii_lowercase();
                KNOWN_WAKEUP_SERVICE_PREFIXES
                    .iter()
                    .any(|p| l.starts_with(p))
            })
            .cloned()
            .or_else(|| services.first().cloned())
            .unwrap_or_default();

        found.push(DiscoveredBleCamera {
            name: display_name,
            mac_address: mac,
            rssi,
            is_likely_trailcam: likely,
            service_uuid: advertised_service,
            char_uuid: String::new(),
            gatt_probed: false,
        });
    }

    found.sort_by(|a, b| {
        b.is_likely_trailcam
            .cmp(&a.is_likely_trailcam)
            .then_with(|| b.rssi.unwrap_or(-120).cmp(&a.rssi.unwrap_or(-120)))
    });

    Ok(found)
}

/// Se connecte temporairement à une caméra BLE pour détecter son service et sa caractéristique GATT d'écriture.
pub async fn inspect_ble_gatt_services(mac_address: &str) -> Result<(String, String), String> {
    let manager = Manager::new()
        .await
        .map_err(|e| format!("Adaptateur Bluetooth indisponible : {e}"))?;
    let adapter = manager
        .adapters()
        .await
        .map_err(|e| e.to_string())?
        .into_iter()
        .next()
        .ok_or_else(|| "Aucun adaptateur Bluetooth détecté.".to_string())?;

    adapter
        .start_scan(ScanFilter::default())
        .await
        .map_err(|e| e.to_string())?;

    let target_mac = mac_address.trim().to_ascii_lowercase();
    let mut target_peripheral = None;

    for _ in 0..12 {
        if let Ok(list) = adapter.peripherals().await {
            if let Some(p) = list
                .into_iter()
                .find(|p| p.address().to_string().to_ascii_lowercase() == target_mac)
            {
                target_peripheral = Some(p);
                break;
            }
        }
        sleep(Duration::from_millis(400)).await;
    }

    let _ = adapter.stop_scan().await;

    let peripheral = target_peripheral
        .ok_or_else(|| format!("Caméra BLE {mac_address} introuvable pour inspection GATT."))?;

    timeout(Duration::from_secs(10), peripheral.connect())
        .await
        .map_err(|_| "Délai dépassé lors de la connexion GATT.".to_string())?
        .map_err(|e| format!("Connexion GATT impossible : {e}"))?;

    let discovery_res: Result<(String, String), String> = async {
        peripheral
            .discover_services()
            .await
            .map_err(|e| format!("Échec découverte services GATT : {e}"))?;

        let mut best_pair: Option<(String, String, bool)> = None;

        for service in peripheral.services() {
            let svc_uuid = service.uuid.to_string();
            let svc_lower = svc_uuid.to_ascii_lowercase();
            let is_known_svc = KNOWN_WAKEUP_SERVICE_PREFIXES
                .iter()
                .any(|p| svc_lower.starts_with(p));

            if svc_lower.starts_with("00001800") || svc_lower.starts_with("00001801") {
                continue;
            }

            for ch in &service.characteristics {
                let writable = ch.properties.contains(CharPropFlags::WRITE)
                    || ch
                        .properties
                        .contains(CharPropFlags::WRITE_WITHOUT_RESPONSE);
                if !writable {
                    continue;
                }

                let char_uuid = ch.uuid.to_string();
                match &best_pair {
                    None => best_pair = Some((svc_uuid.clone(), char_uuid, is_known_svc)),
                    Some((_, _, prev_known)) if !prev_known && is_known_svc => {
                        best_pair = Some((svc_uuid.clone(), char_uuid, true));
                    }
                    _ => {}
                }
            }
        }

        best_pair.map(|(s, c, _)| (s, c)).ok_or_else(|| {
            "Aucune caractéristique GATT accessible en écriture trouvée.".to_string()
        })
    }
    .await;

    let _ = peripheral.disconnect().await;
    discovery_res
}

/// Sonde les IP candidates et le broadcast UDP, puis identifie les endpoints HTTP/RTSP.
async fn scan_network_cameras() -> Vec<DiscoveredNetworkCamera> {
    let mut candidate_ips: BTreeSet<Ipv4Addr> = CANDIDATE_CAMERA_IPS.iter().copied().collect();

    for ip in udp_broadcast_discover().await {
        candidate_ips.insert(ip);
    }

    let mut probes = JoinSet::new();
    for ip in candidate_ips {
        probes.spawn(async move {
            let p80 = tcp_port_open(IpAddr::V4(ip), 80).await;
            let p8080 = tcp_port_open(IpAddr::V4(ip), 8080).await;
            let p554 = tcp_port_open(IpAddr::V4(ip), 554).await;
            (ip, p80, p8080, p554)
        });
    }

    let mut active_hosts = BTreeMap::new();
    while let Some(res) = probes.join_next().await {
        if let Ok((ip, p80, p8080, p554)) = res {
            if p80 || p8080 || p554 {
                let http_port = if p80 { 80 } else { 8080 };
                active_hosts.insert(ip, (http_port, p554));
            }
        }
    }

    let client = Client::builder()
        .user_agent("CameraTerrain/1.0")
        .timeout(Duration::from_millis(1800))
        .build()
        .unwrap_or_else(|_| Client::new());

    let mut cameras = Vec::new();
    for (ip, (http_port, rtsp_open)) in active_hosts {
        let cam = fingerprint_camera(&client, &ip.to_string(), http_port, rtsp_open).await;
        cameras.push(cam);
    }

    cameras
}

async fn tcp_port_open(ip: IpAddr, port: u16) -> bool {
    timeout(Duration::from_millis(550), TcpStream::connect((ip, port)))
        .await
        .map(|r| r.is_ok())
        .unwrap_or(false)
}

/// Envoie des sondes UDP broadcast sur les ports utilisés par les caméras Wi-Fi Xlink / P2P.
async fn udp_broadcast_discover() -> Vec<Ipv4Addr> {
    let mut found = Vec::new();
    let Ok(socket) = UdpSocket::bind("0.0.0.0:0").await else {
        return found;
    };
    let _ = socket.set_broadcast(true);

    let xlink_probe: [u8; 4] = [0xf1, 0x30, 0x00, 0x00];
    let _ = socket.send_to(&xlink_probe, "255.255.255.255:32108").await;
    let _ = socket
        .send_to(b"DISCOVER_TRAILCAM", "255.255.255.255:10000")
        .await;

    let mut buf = [0u8; 512];
    let deadline = tokio::time::Instant::now() + Duration::from_millis(650);

    while tokio::time::Instant::now() < deadline {
        let remaining = deadline.saturating_duration_since(tokio::time::Instant::now());
        match timeout(remaining, socket.recv_from(&mut buf)).await {
            Ok(Ok((_, src))) => {
                if let IpAddr::V4(v4) = src.ip() {
                    if !v4.is_loopback() && !found.contains(&v4) {
                        found.push(v4);
                    }
                }
            }
            _ => break,
        }
    }

    found
}

/// Teste les endpoints connus de TrailCam Go (Novatek, HiSilicon/Xlink, Index DCIM).
async fn fingerprint_camera(
    client: &Client,
    ip: &str,
    http_port: u16,
    rtsp_open: bool,
) -> DiscoveredNetworkCamera {
    let base = if http_port == 80 {
        format!("http://{ip}")
    } else {
        format!("http://{ip}:{http_port}")
    };

    // 1. Protocole TrailCam Go / Novatek (?custom=1&cmd=...)
    let novatek_status = format!("{base}/?custom=1&cmd=3014");
    if let Ok(resp) = client.get(&novatek_status).send().await {
        if resp.status().is_success() {
            if let Ok(text) = resp.text().await {
                if text.contains("<Function>") || text.contains("<Cmd>") || text.contains("3014") {
                    return DiscoveredNetworkCamera {
                        ip: ip.to_string(),
                        http_port,
                        rtsp_open,
                        profile_name: "TrailCam Go / Novatek CGI".to_string(),
                        cmd_get_status: novatek_status,
                        cmd_list_files: format!("{base}/?custom=1&cmd=3015"),
                        cmd_download_base: format!("{base}/DCIM/100MEDIA/{{name}}"),
                        cmd_take_photo: format!("{base}/?custom=1&cmd=1001"),
                        rtsp_url: format!("rtsp://{ip}/livestream/12"),
                    };
                }
            }
        }
    }

    // 2. Protocole HiSilicon / Xlink (com.xlink.trailcamgo)
    let hisi_status = format!("{base}/cgi-bin/hi3510/param.cgi?cmd=getserverinfo");
    if let Ok(resp) = client.get(&hisi_status).send().await {
        if resp.status().is_success() {
            if let Ok(text) = resp.text().await {
                if text.contains("var ") || text.contains("model") || text.contains("softversion") {
                    return DiscoveredNetworkCamera {
                        ip: ip.to_string(),
                        http_port,
                        rtsp_open,
                        profile_name: "HiSilicon / Xlink (TrailCam Go)".to_string(),
                        cmd_get_status: hisi_status,
                        cmd_list_files: format!("{base}/DCIM/100MEDIA/"),
                        cmd_download_base: format!("{base}/DCIM/100MEDIA/{{name}}"),
                        cmd_take_photo: format!("{base}/cgi-bin/hi3510/param.cgi?cmd=snap"),
                        rtsp_url: format!("rtsp://{ip}:554/11"),
                    };
                }
            }
        }
    }

    // 3. Index HTTP standard (DCIM)
    for dir_path in ["/DCIM/100MEDIA/", "/DCIM/100DSCIM/", "/DCIM/", "/"] {
        let candidate_url = format!("{base}{dir_path}");
        if let Ok(resp) = client.get(&candidate_url).send().await {
            if resp.status().is_success() {
                return DiscoveredNetworkCamera {
                    ip: ip.to_string(),
                    http_port,
                    rtsp_open,
                    profile_name: format!("Serveur HTTP ({dir_path})"),
                    cmd_get_status: format!("{base}/"),
                    cmd_list_files: candidate_url.clone(),
                    cmd_download_base: format!("{candidate_url}{{name}}"),
                    cmd_take_photo: String::new(),
                    rtsp_url: format!("rtsp://{ip}/livestream/12"),
                };
            }
        }
    }

    DiscoveredNetworkCamera {
        ip: ip.to_string(),
        http_port,
        rtsp_open,
        profile_name: "Caméra détectée (profil générique)".to_string(),
        cmd_get_status: format!("{base}/"),
        cmd_list_files: format!("{base}/DCIM/"),
        cmd_download_base: format!("{base}/DCIM/{{name}}"),
        cmd_take_photo: String::new(),
        rtsp_url: format!("rtsp://{ip}/livestream/12"),
    }
}

/// Applique les paramètres réseau d'une caméra découverte dans la configuration.
pub fn apply_network_camera_to_config(cfg: &mut AppConfig, cam: &DiscoveredNetworkCamera) {
    cfg.camera_ip = cam.ip.clone();
    cfg.cmd_get_status = cam.cmd_get_status.clone();
    cfg.cmd_list_files = cam.cmd_list_files.clone();
    cfg.cmd_download_base = cam.cmd_download_base.clone();
    if !cam.cmd_take_photo.is_empty() {
        cfg.cmd_take_photo = cam.cmd_take_photo.clone();
    }
    cfg.rtsp_url = cam.rtsp_url.clone();
}
