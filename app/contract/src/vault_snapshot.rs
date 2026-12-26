use aes_gcm::aead::{Aead, AeadCore, OsRng};
use aes_gcm::{Aes256Gcm, KeyInit, Nonce};
use bech32::{Bech32, Hrp};
use hkdf::Hkdf;
use regex::Regex;
use rusqlite::{params, Connection, OpenFlags};
use serde_json::Value;
use sha2::{Digest, Sha256};
use std::collections::BTreeMap;
use std::error::Error;
use std::path::Path;
use std::{fs, sync::LazyLock};

static ISO: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"^\d{4}-\d{2}-\d{2}T\d{2}:\d{2}:\d{2}\.\d{3}Z$").unwrap());

fn cipher(secret: &[u8]) -> Aes256Gcm {
    let mut key = [0; 32];
    Hkdf::<Sha256>::new(None, secret)
        .expand(b"phantombot-vault-v1", &mut key)
        .expect("32-byte vault key");
    Aes256Gcm::new((&key).into())
}

pub fn seed(home: &Path, secrets: &BTreeMap<String, String>) -> Result<(), Box<dyn Error>> {
    seed_fixture(home, "phantom", "env", None, secrets)
}

pub fn seed_vault(
    home: &Path,
    persona: &str,
    identity_file: Option<&str>,
    secrets: &BTreeMap<String, String>,
) -> Result<(), Box<dyn Error>> {
    seed_fixture(home, persona, "vault", identity_file, secrets)
}

fn persona_dir(home: &Path, persona: &str) -> Result<std::path::PathBuf, Box<dyn Error>> {
    if persona.is_empty()
        || !persona
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_'))
    {
        return Err("invalid fixture persona".into());
    }
    Ok(home.join("data/phantombot/personas").join(persona))
}

fn fixture_secret(suite: &str, persona: &str) -> [u8; 32] {
    Sha256::digest(format!("contract-{suite}:{persona}")).into()
}

fn seed_fixture(
    home: &Path,
    persona: &str,
    suite: &str,
    identity_file: Option<&str>,
    secrets: &BTreeMap<String, String>,
) -> Result<(), Box<dyn Error>> {
    let dir = persona_dir(home, persona)?;
    let identity = match identity_file {
        None => "identity.json",
        Some("phantomchat.json") => "phantomchat.json",
        Some(_) => return Err("invalid fixture identity filename".into()),
    };
    fs::create_dir_all(&dir)?;
    let secret = fixture_secret(suite, persona);
    let nsec = bech32::encode::<Bech32>(Hrp::parse("nsec")?, &secret)?;
    fs::write(
        dir.join(identity),
        format!("{{\n  \"nsec\": \"{nsec}\"\n}}\n"),
    )?;
    if identity_file.is_some() {
        return Ok(());
    }
    let db = Connection::open(dir.join("vault.sqlite"))?;
    db.execute_batch(
        "CREATE TABLE secrets (
        name TEXT PRIMARY KEY, nonce BLOB NOT NULL,
        ciphertext BLOB NOT NULL, updated_at TEXT NOT NULL
    )",
    )?;
    let cipher = cipher(&secret);
    for (name, value) in secrets {
        let nonce = Aes256Gcm::generate_nonce(&mut OsRng);
        let ciphertext = cipher
            .encrypt(&nonce, value.as_bytes())
            .map_err(|_| "encrypt test vault row")?;
        db.execute(
            "INSERT INTO secrets VALUES (?1, ?2, ?3, ?4)",
            params![
                name,
                nonce.as_slice(),
                ciphertext,
                "2026-01-01T00:00:00.000Z"
            ],
        )?;
    }
    Ok(())
}

pub fn poison_row(home: &Path, persona: &str, name: &str) -> Result<(), Box<dyn Error>> {
    let db = Connection::open(persona_dir(home, persona)?.join("vault.sqlite"))?;
    db.execute(
        "INSERT INTO secrets VALUES (?1, ?2, ?3, ?4)",
        params![name, &[1_u8; 12], &[2_u8; 32], "2026-01-01T00:00:00.000Z"],
    )?;
    Ok(())
}

pub fn snapshot(home: &Path, show_identity: bool) -> Result<Vec<String>, Box<dyn Error>> {
    let mut lines = Vec::new();
    let personas = home.join("data/phantombot/personas");
    if !personas.exists() {
        return Ok(lines);
    }
    for persona in sorted_entries(&personas)? {
        let name = persona.file_name();
        let name = name.to_string_lossy();
        for entry in sorted_entries(&persona.path())? {
            let filename = entry.file_name();
            let filename = filename.to_string_lossy();
            let suffix = if entry.path().is_dir() { "/" } else { "" };
            if show_identity && filename == "identity.json" {
                let identity = fs::read_to_string(entry.path())
                    .ok()
                    .and_then(|body| serde_json::from_str::<Value>(&body).ok());
                let expected =
                    bech32::encode::<Bech32>(Hrp::parse("nsec")?, &fixture_secret("vault", &name))?;
                let label = match identity {
                    None => "<unreadable>",
                    Some(value)
                        if value.get("nsec").and_then(Value::as_str) == Some(expected.as_str()) =>
                    {
                        "seeded"
                    }
                    Some(_) => "<NEW NSEC>",
                };
                lines.push(format!("{name}/{filename} {label}"));
            } else {
                lines.push(format!("{name}/{filename}{suffix}"));
            }
            if filename == "vault.sqlite" {
                lines.extend(vault_rows(&persona.path())?);
            }
        }
    }
    Ok(lines)
}

fn sorted_entries(dir: &Path) -> std::io::Result<Vec<fs::DirEntry>> {
    let mut entries = fs::read_dir(dir)?.collect::<Result<Vec<_>, _>>()?;
    entries.sort_by_key(fs::DirEntry::file_name);
    Ok(entries)
}

fn vault_rows(dir: &Path) -> Result<Vec<String>, Box<dyn Error>> {
    let key = fs::read_to_string(dir.join("identity.json"))
        .ok()
        .and_then(|body| serde_json::from_str::<Value>(&body).ok())
        .and_then(|identity| bech32::decode(identity.get("nsec")?.as_str()?).ok())
        .filter(|(hrp, secret)| hrp.as_str() == "nsec" && secret.len() == 32)
        .map(|(_, secret)| cipher(&secret));
    let db =
        Connection::open_with_flags(dir.join("vault.sqlite"), OpenFlags::SQLITE_OPEN_READ_ONLY)?;
    let mut stmt =
        match db.prepare("SELECT name, nonce, ciphertext, updated_at FROM secrets ORDER BY name") {
            Ok(stmt) => stmt,
            Err(err) => return Ok(vec![format!("  <no table: {err}>")]),
        };
    let rows = stmt.query_map([], |row| {
        let name: String = row.get(0)?;
        let nonce: Vec<u8> = row.get(1)?;
        let ciphertext: Vec<u8> = row.get(2)?;
        let time: String = row.get(3)?;
        let value = key
            .as_ref()
            .filter(|_| nonce.len() == 12)
            .and_then(|key| {
                key.decrypt(Nonce::from_slice(&nonce), ciphertext.as_ref())
                    .ok()
            })
            .map(|text| serde_json::json!(String::from_utf8_lossy(&text)).to_string())
            .unwrap_or_else(|| "<undecryptable>".to_string());
        let time = if ISO.is_match(&time) {
            "<TIME>".to_string()
        } else {
            serde_json::json!(time).to_string()
        };
        Ok(format!(
            "  {name} = {value} (nonce {}, {time})",
            nonce.len()
        ))
    })?;
    Ok(rows.collect::<Result<Vec<_>, _>>()?)
}
