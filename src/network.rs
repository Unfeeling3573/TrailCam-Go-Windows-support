use crate::config::{
    camera_url, download_dir, url_quote_strict, AppConfig, APP_TITLE, HTTP_TIMEOUT_SECS,
    MAX_RESPONSE_BYTES,
};
use crate::parser::{format_size, safe_filename, FileRecord};
use reqwest::Client;
use std::collections::HashMap;
use std::path::Path;
use std::process::{Command, Stdio};
use std::time::Duration;
use tokio::fs::{self, File};
use tokio::io::AsyncWriteExt;
use url::Url;

pub fn build_http_client() -> Result<Client, String> {
    Client::builder()
        .user_agent("CameraTerrain/1.0")
        .timeout(Duration::from_secs(HTTP_TIMEOUT_SECS))
        .build()
        .map_err(|e| format!("Impossible d'initialiser le client HTTP : {e}"))
}

/// Lit une réponse HTTP de contrôle en limitant la taille en mémoire à 2 Mio.
pub async fn http_get_limited(client: &Client, url: &str) -> Result<(u16, String, usize), String> {
    let mut response = client
        .get(url)
        .header("Accept", "*/*")
        .send()
        .await
        .map_err(|e| format!("Erreur réseau sur {url} : {e}"))?;

    let status = response.status().as_u16();
    let mut buffer = Vec::new();

    while let Some(chunk) = response
        .chunk()
        .await
        .map_err(|e| format!("Erreur de lecture HTTP : {e}"))?
    {
        if buffer.len() + chunk.len() > MAX_RESPONSE_BYTES {
            return Err("Réponse trop volumineuse (limite de 2 Mio)".to_string());
        }
        buffer.extend_from_slice(&chunk);
    }

    let len = buffer.len();
    let body = String::from_utf8_lossy(&buffer).into_owned();
    Ok((status, body, len))
}

/// Résout l'URL de téléchargement d'un fichier en vérifiant que l'hôte correspond à la caméra.
pub fn resolve_download_url(config: &AppConfig, row: &FileRecord) -> Result<String, String> {
    let base = config.cmd_download_base.trim();
    if base.is_empty() {
        return Err(
            "CMD_DOWNLOAD_BASE n’est pas configuré. Renseignez-le dans l’onglet Paramètres."
                .to_string(),
        );
    }

    let empty = HashMap::new();
    if !row.url.is_empty() {
        let list_url_str = camera_url(
            &config.cmd_list_files,
            &config.camera_ip,
            "CMD_LIST_FILES",
            &empty,
        )?;
        let list_url = Url::parse(&list_url_str).map_err(|e| e.to_string())?;
        let resolved = list_url
            .join(&row.url)
            .map_err(|e| format!("URL fichier invalide ({}) : {e}", row.url))?;

        let expected_str = camera_url(base, &config.camera_ip, "CMD_DOWNLOAD_BASE", &empty)?;
        let expected = Url::parse(&expected_str).map_err(|e| e.to_string())?;

        let valid_scheme = resolved.scheme() == "http" || resolved.scheme() == "https";
        let same_host = resolved.host_str().map(str::to_ascii_lowercase)
            == expected.host_str().map(str::to_ascii_lowercase);

        if !valid_scheme || !same_host {
            return Err(
                "Le lien du fichier pointe vers un autre hôte que la caméra ; téléchargement refusé"
                    .to_string(),
            );
        }
        return Ok(resolved.to_string());
    }

    let template_keys = ["{name}", "{path}", "{id}", "{url}"];
    if template_keys.iter().any(|k| base.contains(k)) {
        let mut values = HashMap::new();
        values.insert("name", row.name.clone());
        values.insert("path", row.path.clone());
        values.insert(
            "id",
            if row.id.is_empty() {
                row.name.clone()
            } else {
                row.id.clone()
            },
        );
        values.insert("url", String::new());
        return camera_url(base, &config.camera_ip, "CMD_DOWNLOAD_BASE", &values);
    }

    let encoded_name = url_quote_strict(&row.path);
    let separator = if base.ends_with(['/', '=', '?']) {
        ""
    } else {
        "/"
    };
    let joined = format!("{}{}{}", base.trim_end_matches('/'), separator, encoded_name);
    camera_url(&joined, &config.camera_ip, "CMD_DOWNLOAD_BASE", &empty)
}

/// Télécharge un fichier en flux vers `captures_camera` avec fichier `.part` atomique.
pub async fn download_one<F, L>(
    client: &Client,
    config: &AppConfig,
    row: &FileRecord,
    index: usize,
    total: usize,
    mut on_progress: F,
    mut on_log: L,
) -> Result<(), String>
where
    F: FnMut(f32, String),
    L: FnMut(String),
{
    let url = resolve_download_url(config, row)?;
    on_log(format!("Téléchargement GET {url}"));

    let dir = download_dir();
    fs::create_dir_all(&dir)
        .await
        .map_err(|e| format!("Impossible de créer {} : {e}", dir.display()))?;

    let filename = safe_filename(&row.name);
    let mut destination = dir.join(&filename);
    let stem = destination
        .file_stem()
        .and_then(|s| s.to_str())
        .unwrap_or("capture")
        .to_string();
    let ext = destination
        .extension()
        .and_then(|e| e.to_str())
        .map(|e| format!(".{e}"))
        .unwrap_or_default();

    let mut attempt = 2usize;
    while destination.exists() {
        destination = dir.join(format!("{stem} ({attempt}){ext}"));
        attempt += 1;
    }

    let dest_name = destination
        .file_name()
        .and_then(|n| n.to_str())
        .unwrap_or("capture")
        .to_string();
    let temp = dir.join(format!("{dest_name}.part"));

    let result: Result<u64, String> = async {
        let mut response = client
            .get(&url)
            .send()
            .await
            .map_err(|e| format!("Erreur HTTP lors du téléchargement : {e}"))?;

        if !response.status().is_success() {
            return Err(format!(
                "La caméra a répondu HTTP {} pour {}",
                response.status(),
                dest_name
            ));
        }

        let content_length = response.content_length().unwrap_or(0);
        let mut file = File::create(&temp)
            .await
            .map_err(|e| format!("Impossible de créer {} : {e}", temp.display()))?;

        let mut received: u64 = 0;
        while let Some(chunk) = response
            .chunk()
            .await
            .map_err(|e| format!("Erreur pendant le transfert : {e}"))?
        {
            file.write_all(&chunk)
                .await
                .map_err(|e| format!("Erreur d'écriture disque : {e}"))?;
            received += chunk.len() as u64;

            let percentage = if content_length > 0 {
                let fraction = (received as f32 / content_length as f32).min(1.0);
                ((index as f32 + fraction) / total as f32) * 100.0
            } else {
                (index as f32 / total as f32) * 100.0
            };

            on_progress(
                percentage,
                format!("{dest_name} · {}", format_size(Some(received))),
            );
        }

        file.flush().await.map_err(|e| e.to_string())?;
        drop(file);

        fs::rename(&temp, &destination)
            .await
            .map_err(|e| format!("Impossible de finaliser {} : {e}", destination.display()))?;

        Ok(received)
    }
    .await;

    match result {
        Ok(received) => {
            on_log(format!(
                "Enregistré : {} ({})",
                destination.display(),
                format_size(Some(received))
            ));
            Ok(())
        }
        Err(err) => {
            let _ = fs::remove_file(&temp).await;
            Err(err)
        }
    }
}

/// Lance VLC ou FFplay sur le flux RTSP de la caméra.
pub fn open_rtsp_stream(rtsp_url: &str) -> Result<String, String> {
    let url = rtsp_url.trim();
    if !url.starts_with("rtsp://") {
        return Err(
            "Renseignez une URL commençant par rtsp:// dans l’onglet Paramètres.".to_string(),
        );
    }

    let (player_path, is_vlc) = find_media_player().ok_or_else(|| {
        "Installez VLC ou FFplay et vérifiez que son exécutable est accessible via PATH."
            .to_string()
    })?;

    let player_name = Path::new(&player_path)
        .file_name()
        .and_then(|n| n.to_str())
        .unwrap_or("lecteur")
        .to_string();

    let mut cmd = Command::new(&player_path);
    if is_vlc {
        cmd.args(["--no-video-title-show", url]);
    } else {
        cmd.args([
            "-loglevel",
            "warning",
            "-fflags",
            "nobuffer",
            "-flags",
            "low_delay",
            "-framedrop",
            "-rtsp_transport",
            "tcp",
            "-window_title",
            APP_TITLE,
            url,
        ]);
    }

    cmd.stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null());

    #[cfg(target_os = "windows")]
    {
        use std::os::windows::process::CommandExt;
        const CREATE_NEW_PROCESS_GROUP: u32 = 0x0000_0200;
        cmd.creation_flags(CREATE_NEW_PROCESS_GROUP);
    }

    cmd.spawn()
        .map_err(|e| format!("Impossible de lancer le lecteur : {e}"))?;

    Ok(format!("Ouverture du flux dans {player_name} : {url}"))
}

fn find_media_player() -> Option<(String, bool)> {
    let candidates = if cfg!(target_os = "windows") {
        vec![("vlc.exe", true), ("ffplay.exe", false)]
    } else {
        vec![("vlc", true), ("ffplay", false)]
    };

    if let Some(paths) = std::env::var_os("PATH") {
        for dir in std::env::split_paths(&paths) {
            for (bin, is_vlc) in &candidates {
                let full = dir.join(bin);
                if full.is_file() {
                    return Some((full.to_string_lossy().into_owned(), *is_vlc));
                }
            }
        }
    }

    // Emplacements standards sous Windows si non ajoutés au PATH
    #[cfg(target_os = "windows")]
    {
        let standard_vlc = [
            r"C:\Program Files\VideoLAN\VLC\vlc.exe",
            r"C:\Program Files (x86)\VideoLAN\VLC\vlc.exe",
        ];
        for path in standard_vlc {
            if Path::new(path).is_file() {
                return Some((path.to_string(), true));
            }
        }
    }

    None
}