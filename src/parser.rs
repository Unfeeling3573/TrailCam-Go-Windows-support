use crate::config::MAX_FILES;
use percent_encoding::percent_decode_str;
use scraper::{Html, Selector};
use serde_json::Value;
use std::path::Path;

#[derive(Debug, Clone)]
pub struct FileRecord {
    pub name: String,
    pub path: String,
    pub url: String,
    pub id: String,
    pub size: Option<u64>,
    pub kind: String,
}

/// Normalise les formats courants JSON, XML Novatek, HTML et texte brut en entrées de fichiers.
pub fn parse_file_records(payload: &str) -> Result<Vec<FileRecord>, String> {
    let items: Vec<Value> = match serde_json::from_str::<Value>(payload) {
        Ok(Value::Array(arr)) => arr,
        Ok(Value::Object(map)) => {
            let list_keys = ["files", "items", "records", "photos", "videos", "data", "result"];
            let found = list_keys
                .iter()
                .find_map(|k| map.get(*k).and_then(|v| v.as_array()).cloned());

            if let Some(arr) = found {
                arr
            } else {
                let single_keys = ["name", "filename", "file", "path", "url"];
                if single_keys.iter().any(|k| map.contains_key(*k)) {
                    vec![Value::Object(map)]
                } else {
                    Vec::new()
                }
            }
        }
        Ok(_) => {
            return Err(
                "Format de réponse non reconnu : attendez une liste JSON, un index HTML/XML ou une liste de noms"
                    .to_string(),
            )
        }
        Err(_) => {
            let xml_items = extract_xml_files(payload);
            if !xml_items.is_empty() {
                xml_items
            } else {
                let links = extract_html_links(payload);
                if !links.is_empty() {
                    links
                } else {
                    payload
                        .lines()
                        .map(str::trim)
                        .filter(|line| {
                            !line.is_empty()
                                && !line.starts_with('#')
                                && !line.starts_with("//")
                                && !line.starts_with('<')
                        })
                        .map(|line| Value::String(line.to_string()))
                        .collect()
                }
            }
        }
    };

    let mut rows = Vec::new();
    for raw in items.into_iter().take(MAX_FILES) {
        let (mut name, path, url, size, file_id) = match raw {
            Value::String(s) => {
                let trimmed = s.trim().to_string();
                (trimmed.clone(), trimmed, String::new(), None, String::new())
            }
            Value::Object(obj) => {
                let path = first_str(&obj, &["path", "file", "filename", "name"]);
                let url = first_str(&obj, &["downloadUrl", "download_url", "url", "href"]);
                let file_id = first_str(&obj, &["id", "fileId", "file_id"]);
                let mut name = first_str(&obj, &["name", "filename", "fileName"]);

                if name.is_empty() {
                    let leaf = path.rsplit('/').next().unwrap_or("");
                    let decoded = percent_decode_str(leaf).decode_utf8_lossy().to_string();
                    name = if !decoded.is_empty() {
                        decoded
                    } else {
                        file_id.clone()
                    };
                }

                let size = ["size", "filesize", "fileSize"]
                    .iter()
                    .find_map(|k| obj.get(*k))
                    .and_then(|v| {
                        v.as_u64()
                            .or_else(|| v.as_str().and_then(|s| s.trim().parse::<u64>().ok()))
                    });

                (name, path, url, size, file_id)
            }
            _ => continue,
        };

        name = name.trim().to_string();
        if name.is_empty() || name == "." || name == ".." {
            continue;
        }

        let normalized_name = name.replace('\\', "/");
        let ext = Path::new(&normalized_name)
            .extension()
            .and_then(|e| e.to_str())
            .map(|e| e.to_ascii_lowercase())
            .unwrap_or_default();

        let kind = match ext.as_str() {
            "mp4" | "mov" | "avi" | "mkv" | "m4v" => "Vidéo",
            _ => "Photo",
        }
        .to_string();

        rows.push(FileRecord {
            path: if path.is_empty() { name.clone() } else { path },
            name,
            url,
            id: file_id,
            size,
            kind,
        });
    }

    Ok(rows)
}

fn first_str(obj: &serde_json::Map<String, Value>, keys: &[&str]) -> String {
    keys.iter()
        .find_map(|k| obj.get(*k))
        .and_then(|v| match v {
            Value::String(s) => Some(s.clone()),
            Value::Number(n) => Some(n.to_string()),
            _ => None,
        })
        .unwrap_or_default()
}

/// Extrait les entrées `<File><NAME>...</NAME><FPATH>...</FPATH><SIZE>...</SIZE></File>` des caméras Novatek / TrailCam Go.
fn extract_xml_files(payload: &str) -> Vec<Value> {
    let document = Html::parse_fragment(payload);
    let Ok(file_sel) = Selector::parse("file") else {
        return Vec::new();
    };
    let name_sel = Selector::parse("name").ok();
    let fpath_sel = Selector::parse("fpath").ok();
    let size_sel = Selector::parse("size").ok();

    let mut out = Vec::new();
    for file_el in document.select(&file_sel) {
        let name = name_sel
            .as_ref()
            .and_then(|s| file_el.select(s).next())
            .map(|e| e.text().collect::<Vec<_>>().join("").trim().to_string())
            .unwrap_or_default();

        let raw_fpath = fpath_sel
            .as_ref()
            .and_then(|s| file_el.select(s).next())
            .map(|e| e.text().collect::<Vec<_>>().join("").trim().to_string())
            .unwrap_or_default();

        let size_str = size_sel
            .as_ref()
            .and_then(|s| file_el.select(s).next())
            .map(|e| e.text().collect::<Vec<_>>().join("").trim().to_string())
            .unwrap_or_default();

        if name.is_empty() && raw_fpath.is_empty() {
            continue;
        }

        // Convertit "A:\DCIM\100MEDIA\IMAG0001.JPG" en "/DCIM/100MEDIA/IMAG0001.JPG"
        let clean_path = raw_fpath
            .trim_start_matches(|c: char| c.is_ascii_alphabetic() || c == ':')
            .replace('\\', "/");

        let final_name = if !name.is_empty() {
            name
        } else {
            clean_path
                .rsplit('/')
                .next()
                .unwrap_or(&clean_path)
                .to_string()
        };

        out.push(serde_json::json!({
            "name": final_name,
            "path": if clean_path.is_empty() { final_name.clone() } else { clean_path },
            "size": size_str,
        }));
    }
    out
}

fn extract_html_links(payload: &str) -> Vec<Value> {
    let document = Html::parse_fragment(payload);
    let Ok(selector) = Selector::parse("a[href]") else {
        return Vec::new();
    };

    let mut out = Vec::new();
    for element in document.select(&selector) {
        let Some(href_raw) = element.value().attr("href") else {
            continue;
        };
        let href = href_raw.trim();
        if href.is_empty() || href == "../" || href == "./" {
            continue;
        }

        let title: String = element
            .text()
            .collect::<Vec<_>>()
            .join("")
            .trim()
            .to_string();
        let name = if title.is_empty() {
            let leaf = href.rsplit('/').next().unwrap_or(href);
            percent_decode_str(leaf).decode_utf8_lossy().to_string()
        } else {
            title
        };

        out.push(serde_json::json!({
            "name": name,
            "url": href,
        }));
    }
    out
}

/// Retire les séparateurs et caractères interdits avant d'écrire sur disque.
pub fn safe_filename(name: &str) -> String {
    let leaf = name.rsplit(['/', '\\']).next().unwrap_or(name);
    let cleaned: String = leaf
        .chars()
        .map(|c| match c {
            '<' | '>' | ':' | '"' | '/' | '\\' | '|' | '?' | '*' | '\x00'..='\x1f' => '_',
            _ => c,
        })
        .collect();

    let trimmed = cleaned.trim_matches([' ', '.']);
    if trimmed.is_empty() {
        "capture".to_string()
    } else {
        trimmed.to_string()
    }
}

pub fn format_size(size: Option<u64>) -> String {
    match size {
        None => "—".to_string(),
        Some(s) if s < 1024 => format!("{s} o"),
        Some(s) if s < 1024 * 1024 => format!("{:.1} Ko", s as f64 / 1024.0),
        Some(s) => format!("{:.1} Mo", s as f64 / (1024.0 * 1024.0)),
    }
}
