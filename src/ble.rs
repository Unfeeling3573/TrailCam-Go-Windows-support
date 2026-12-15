use btleplug::api::{Central, Manager as _, Peripheral as _, ScanFilter, WriteType};
use btleplug::platform::Manager;
use std::time::Duration;
use tokio::time::{sleep, timeout};

fn normalize_id(input: &str) -> String {
    input
        .chars()
        .filter(|c| c.is_ascii_alphanumeric())
        .collect::<String>()
        .to_ascii_lowercase()
}

/// Envoie la trame hexadécimale de réveil Wi-Fi via Bluetooth Low Energy.
pub async fn send_ble_wakeup<L>(
    mac_address: &str,
    service_uuid: &str,
    char_uuid: &str,
    wakeup_hex: &str,
    mut on_log: L,
) -> Result<String, String>
where
    L: FnMut(String),
{
    let cleaned_hex: String = wakeup_hex.chars().filter(|c| !c.is_whitespace()).collect();
    let payload = hex::decode(&cleaned_hex)
        .map_err(|e| format!("BLE_WAKEUP_HEX doit contenir une suite hexadécimale valide : {e}"))?;

    if payload.is_empty() {
        return Err("BLE_WAKEUP_HEX est vide".to_string());
    }

    on_log(format!(
        "BLE {} : envoi de {} octet(s)",
        mac_address.trim(),
        payload.len()
    ));

    let manager = Manager::new()
        .await
        .map_err(|e| format!("Adaptateur Bluetooth indisponible : {e}"))?;

    let adapters = manager
        .adapters()
        .await
        .map_err(|e| format!("Erreur lors de la recherche d'adaptateurs BLE : {e}"))?;

    let adapter = adapters
        .into_iter()
        .next()
        .ok_or_else(|| "Aucun adaptateur Bluetooth détecté sur cet appareil.".to_string())?;

    adapter
        .start_scan(ScanFilter::default())
        .await
        .map_err(|e| format!("Impossible de démarrer le scan BLE : {e}"))?;

    let target_mac = normalize_id(mac_address);
    let mut found_peripheral = None;

    for _ in 0..24 {
        let peripherals = adapter
            .peripherals()
            .await
            .map_err(|e| format!("Erreur scan BLE : {e}"))?;

        for p in peripherals {
            let addr = normalize_id(&p.address().to_string());
            if addr == target_mac {
                found_peripheral = Some(p);
                break;
            }
        }

        if found_peripheral.is_some() {
            break;
        }
        sleep(Duration::from_millis(500)).await;
    }

    let _ = adapter.stop_scan().await;

    let peripheral = found_peripheral.ok_or_else(|| {
        format!(
            "Périphérique BLE introuvable après 12 s : {}",
            mac_address.trim()
        )
    })?;

    timeout(Duration::from_secs(12), peripheral.connect())
        .await
        .map_err(|_| "Délai dépassé lors de la connexion BLE (12 s)".to_string())?
        .map_err(|e| format!("Échec de connexion BLE : {e}"))?;

    let write_result: Result<(), String> = async {
        peripheral
            .discover_services()
            .await
            .map_err(|e| format!("Échec de découverte des services GATT : {e}"))?;

        let target_service = normalize_id(service_uuid);
        let target_char = normalize_id(char_uuid);

        let services = peripheral.services();
        let service = services
            .iter()
            .find(|s| normalize_id(&s.uuid.to_string()) == target_service)
            .ok_or_else(|| format!("Service BLE absent : {}", service_uuid.trim()))?;

        let characteristic = service
            .characteristics
            .iter()
            .find(|c| normalize_id(&c.uuid.to_string()) == target_char)
            .ok_or_else(|| format!("Caractéristique BLE absente : {}", char_uuid.trim()))?;

        let write_type = if characteristic
            .properties
            .contains(btleplug::api::CharPropFlags::WRITE)
        {
            WriteType::WithResponse
        } else {
            WriteType::WithoutResponse
        };

        peripheral
            .write(characteristic, &payload, write_type)
            .await
            .map_err(|e| format!("Échec d'écriture GATT : {e}"))?;

        Ok(())
    }
    .await;

    let _ = peripheral.disconnect().await;
    write_result?;

    Ok("BLE envoyé".to_string())
}
