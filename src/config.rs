use percent_encoding::{utf8_percent_encode, NON_ALPHANUMERIC};
use serde::{Deserialize, Serialize};
use std::collections::HashMap;
use std::fs;
use std::path::PathBuf;
use url::Url;

pub const APP_TITLE: &str = "Caméra de terrain";
pub const HTTP_TIMEOUT_SECS: u64 = 10;
pub const MAX_RESPONSE_BYTES: usize = 2 * 1024 * 1024;
pub const MAX_FILES: usize = 5000;
pub const MAX_LOG_CHARS: usize = 32_000;

/// Palette visuelle adaptée de Unslop (Damir Sokolovsky, CC BY 4.0)
pub mod colors {
    use eframe::egui::Color32;

    pub const BACKGROUND: Color32 = Color32::from_rgb(0x14, 0x14, 0x15);
    pub const DEEP: Color32 = Color32::from_rgb(0x10, 0x10, 0x11);
    pub const SURFACE: Color32 = Color32::from_rgb(0x1b, 0x1b, 0x1d);
    pub const RAISED: Color32 = Color32::from_rgb(0x24, 0x24, 0x26);
    pub const LINE: Color32 = Color32::from_rgb(0x34, 0x34, 0x37);
    pub const TEXT: Color32 = Color32::from_rgb(0xed, 0xed, 0xed);
    pub const SECONDARY: Color32 = Color32::from_rgb(0xb2, 0xb2, 0xb7);
    pub const MUTED: Color32 = Color32::from_rgb(0x8a, 0x8a, 0x90);
    pub const AMBER: Color32 = Color32::from_rgb(0xe0, 0xaa, 0x53);
    pub const AMBER_DARK: Color32 = Color32::from_rgb(0x26, 0x1f, 0x14);
    pub const AMBER_TEXT: Color32 = Color32::from_rgb(0x17, 0x13, 0x0d);
    pub const GREEN: Color32 = Color32::from_rgb(0x63, 0xbd, 0x8b);
    pub const RED: Color32 = Color32::from_rgb(0xdf, 0x77, 0x77);
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct AppConfig {
    #[serde(rename = "CAMERA_IP")]
    pub camera_ip: String,
    #[serde(rename = "CMD_LIST_FILES")]
    pub cmd_list_files: String,
    #[serde(rename = "CMD_DOWNLOAD_BASE")]
    pub cmd_download_base: String,
    #[serde(rename = "CMD_TAKE_PHOTO")]
    pub cmd_take_photo: String,
    #[serde(rename = "CMD_GET_STATUS")]
    pub cmd_get_status: String,
    #[serde(rename = "RTSP_URL")]
    pub rtsp_url: String,
    #[serde(rename = "BLE_MAC_ADDRESS")]
    pub ble_mac_address: String,
    #[serde(rename = "BLE_UUID_SERVICE")]
    pub ble_uuid_service: String,
    #[serde(rename = "BLE_UUID_CHAR")]
    pub ble_uuid_char: String,
    #[serde(rename = "BLE_WAKEUP_HEX")]
    pub ble_wakeup_hex: String,
}

impl Default for AppConfig {
    fn default() -> Self {
        Self {
            camera_ip: "192.168.1.1".to_string(),
            cmd_list_files: String::new(),
            cmd_download_base: String::new(),
            cmd_take_photo: String::new(),
            cmd_get_status: String::new(),
            rtsp_url: "rtsp://192.168.1.1/livestream/12".to_string(),
            ble_mac_address: String::new(),
            ble_uuid_service: String::new(),
            ble_uuid_char: String::new(),
            ble_wakeup_hex: String::new(),
        }
    }
}

pub fn app_dir() -> PathBuf {
    std::env::current_exe()
        .ok()
        .and_then(|p| p.parent().map(|d| d.to_path_buf()))
        .unwrap_or_else(|| PathBuf::from("."))
}

pub fn download_dir() -> PathBuf {
    app_dir().join("captures_camera")
}

pub fn app_data_dir() -> PathBuf {
    if let Some(base) = dirs::config_dir() {
        if cfg!(target_os = "windows") {
            base.join("CameraTerrain")
        } else {
            base.join("camera-terrain")
        }
    } else {
        PathBuf::from(".camera-terrain")
    }
}

pub fn config_file_path() -> PathBuf {
    app_data_dir().join("settings.json")
}

/// Charge les paramètres utilisateur en signalant d'éventuelles erreurs de lecture ou de format.
pub fn load_config() -> (AppConfig, Option<String>) {
    let mut config = AppConfig::default();
    let path = config_file_path();

    let raw = match fs::read_to_string(&path) {
        Ok(content) => content,
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => return (config, None),
        Err(err) => {
            return (
                config,
                Some(format!("Impossible de lire {} : {}", path.display(), err)),
            )
        }
    };

    let value: serde_json::Value = match serde_json::from_str(&raw) {
        Ok(val) => val,
        Err(err) => {
            return (
                config,
                Some(format!(
                    "Le fichier {} contient un JSON invalide : {}",
                    path.display(),
                    err
                )),
            )
        }
    };

    let Some(map) = value.as_object() else {
        return (
            config,
            Some(format!(
                "Le fichier {} doit contenir un objet JSON.",
                path.display()
            )),
        );
    };

    let mut invalid_keys = Vec::new();
    let mut extract = |key: &str, target: &mut String| {
        if let Some(v) = map.get(key) {
            if let Some(s) = v.as_str() {
                *target = s.to_string();
            } else {
                invalid_keys.push(key.to_string());
            }
        }
    };

    extract("CAMERA_IP", &mut config.camera_ip);
    extract("CMD_LIST_FILES", &mut config.cmd_list_files);
    extract("CMD_DOWNLOAD_BASE", &mut config.cmd_download_base);
    extract("CMD_TAKE_PHOTO", &mut config.cmd_take_photo);
    extract("CMD_GET_STATUS", &mut config.cmd_get_status);
    extract("RTSP_URL", &mut config.rtsp_url);
    extract("BLE_MAC_ADDRESS", &mut config.ble_mac_address);
    extract("BLE_UUID_SERVICE", &mut config.ble_uuid_service);
    extract("BLE_UUID_CHAR", &mut config.ble_uuid_char);
    extract("BLE_WAKEUP_HEX", &mut config.ble_wakeup_hex);

    if !invalid_keys.is_empty() {
        return (
            config,
            Some(format!(
                "Valeur invalide pour : {}",
                invalid_keys.join(", ")
            )),
        );
    }

    (config, None)
}

/// Enregistre la configuration de manière atomique via un fichier temporaire.
pub fn save_config(config: &AppConfig) -> Result<(), String> {
    let dir = app_data_dir();
    fs::create_dir_all(&dir).map_err(|e| e.to_string())?;

    let target = config_file_path();
    let temp = dir.join("settings.json.tmp");
    let mut json = serde_json::to_string_pretty(config).map_err(|e| e.to_string())?;
    json.push('\n');

    fs::write(&temp, json).map_err(|e| e.to_string())?;
    fs::rename(&temp, &target).map_err(|e| e.to_string())?;
    Ok(())
}

/// Encode un paramètre d'URL (équivalent à `urllib.parse.quote(val, safe="")`).
pub fn url_quote_strict(value: &str) -> String {
    utf8_percent_encode(value, NON_ALPHANUMERIC).to_string()
}

/// Construit une URL caméra à partir d'un endpoint absolu ou relatif.
pub fn camera_url(
    endpoint: &str,
    camera_ip: &str,
    setting_name: &str,
    values: &HashMap<&str, String>,
) -> Result<String, String> {
    if endpoint.trim().is_empty() {
        return Err(format!(
            "{setting_name} n’est pas configuré. Renseignez-le dans l’onglet Paramètres."
        ));
    }

    let mut resolved = endpoint.to_string();
    resolved = resolved.replace("{CAMERA_IP}", &url_quote_strict(camera_ip));
    for (k, v) in values {
        resolved = resolved.replace(&format!("{{{k}}}"), &url_quote_strict(v));
    }

    if let Ok(parsed) = Url::parse(&resolved) {
        if (parsed.scheme() == "http" || parsed.scheme() == "https") && parsed.has_host() {
            return Ok(resolved);
        }
    }

    if camera_ip.trim().is_empty() {
        return Err(
            "CAMERA_IP doit être renseignée dans l’onglet Paramètres pour un endpoint relatif."
                .to_string(),
        );
    }

    let root_str = format!("http://{}/", camera_ip.trim().trim_end_matches('/'));
    let root = Url::parse(&root_str)
        .map_err(|e| format!("Adresse CAMERA_IP invalide ({root_str}) : {e}"))?;

    let joined = root
        .join(&resolved)
        .map_err(|e| format!("Endpoint invalide ({resolved}) : {e}"))?;
    Ok(joined.to_string())
}
