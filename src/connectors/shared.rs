//! Archivos que el agente comparte con el móvil del usuario (`movil__file_share`).
//!
//! El puente copia el archivo a una carpeta del usuario (`JARVIS_SHARED_FILES`, la pone JarvisAgents)
//! y al móvil solo le llega su ficha: id, nombre, tamaño, tipo y cuándo caduca. El móvil lo descarga
//! con su token por `GET /api/files/<id>`. Cada archivo dura [`TTL_SECONDS`] (10 días) y lo caducado se
//! borra cada vez que se comparte, se lista o se pide algo.
//!
//! ```text
//! <carpeta>/<id>/data        el archivo
//! <carpeta>/<id>/meta.json   {"id", "name", "size", "mime", "created", "expires"}
//! ```

use serde_json::{Value, json};
use std::io::Read;
use std::path::{Path, PathBuf};
use std::time::{SystemTime, UNIX_EPOCH};

/// Variable de entorno con la carpeta de archivos compartidos del usuario.
pub const ENV: &str = "JARVIS_SHARED_FILES";
/// Cuánto dura un archivo compartido: 10 días.
pub const TTL_SECONDS: u64 = 10 * 24 * 3600;
/// Tamaño máximo de un archivo compartido (512 MB).
pub const MAX_BYTES: u64 = 512 * 1024 * 1024;

pub fn now() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0)
}

/// La carpeta del usuario, si el motor corre bajo JarvisAgents.
pub fn dir_from_env() -> Option<PathBuf> {
    std::env::var_os(ENV)
        .filter(|v| !v.is_empty())
        .map(PathBuf::from)
}

/// Tipo MIME por la extensión (lo que necesita el móvil para abrirlo bien).
pub fn mime(name: &str) -> &'static str {
    let ext = name
        .rsplit_once('.')
        .map(|(_, e)| e.to_ascii_lowercase())
        .unwrap_or_default();
    match ext.as_str() {
        "apk" => "application/vnd.android.package-archive",
        "pdf" => "application/pdf",
        "zip" => "application/zip",
        "gz" | "tgz" => "application/gzip",
        "json" => "application/json",
        "txt" | "log" | "md" | "csv" | "toml" | "yaml" | "yml" | "rs" | "kt" | "py" | "sh" => "text/plain",
        "html" | "htm" => "text/html",
        "png" => "image/png",
        "jpg" | "jpeg" => "image/jpeg",
        "gif" => "image/gif",
        "webp" => "image/webp",
        "svg" => "image/svg+xml",
        "mp3" => "audio/mpeg",
        "wav" => "audio/wav",
        "ogg" => "audio/ogg",
        "mp4" => "video/mp4",
        "webm" => "video/webm",
        "doc" => "application/msword",
        "docx" => "application/vnd.openxmlformats-officedocument.wordprocessingml.document",
        "xls" => "application/vnd.ms-excel",
        "xlsx" => "application/vnd.openxmlformats-officedocument.spreadsheetml.sheet",
        "ppt" => "application/vnd.ms-powerpoint",
        "pptx" => "application/vnd.openxmlformats-officedocument.presentationml.presentation",
        _ => "application/octet-stream",
    }
}

/// Un id de 32 caracteres hexadecimales al azar.
fn new_id() -> Result<String, String> {
    let mut bytes = [0u8; 16];
    std::fs::File::open("/dev/urandom")
        .and_then(|mut f| f.read_exact(&mut bytes))
        .map_err(|e| format!("no se pudo generar el id: {e}"))?;
    Ok(bytes.iter().map(|b| format!("{b:02x}")).collect())
}

/// ¿Es un id válido (y no una ruta)?
pub fn valid_id(id: &str) -> bool {
    id.len() == 32 && id.bytes().all(|b| b.is_ascii_hexdigit())
}

/// Nombre que verá el usuario: sin rutas ni caracteres de control, como mucho 120 caracteres.
fn clean_name(name: &str) -> String {
    let base = name.rsplit(['/', '\\']).next().unwrap_or(name);
    let clean: String = base
        .chars()
        .filter(|c| !c.is_control())
        .take(120)
        .collect();
    let clean = clean.trim().trim_start_matches('.').to_string();
    if clean.is_empty() { "archivo".into() } else { clean }
}

fn private_dir(path: &Path) -> std::io::Result<()> {
    std::fs::create_dir_all(path)?;
    std::fs::set_permissions(path, std::os::unix::fs::PermissionsExt::from_mode(0o700))
}

/// Copia [path] al almacén y devuelve su ficha.
pub fn share(dir: &Path, path: &Path, name: Option<&str>, now: u64) -> Result<Value, String> {
    let meta = std::fs::metadata(path)
        .map_err(|e| format!("no se puede leer «{}»: {e}", path.display()))?;
    if !meta.is_file() {
        return Err(format!(
            "«{}» no es un archivo (para una carpeta, comprímela antes)",
            path.display()
        ));
    }
    if meta.len() > MAX_BYTES {
        return Err(format!(
            "«{}» ocupa {} MB; el máximo es {} MB",
            path.display(),
            meta.len() / (1024 * 1024),
            MAX_BYTES / (1024 * 1024)
        ));
    }
    sweep(dir, now);
    private_dir(dir).map_err(|e| format!("no se pudo preparar la carpeta de archivos: {e}"))?;
    let id = new_id()?;
    let target = dir.join(&id);
    private_dir(&target).map_err(|e| format!("no se pudo preparar la carpeta de archivos: {e}"))?;
    let result = (|| {
        std::fs::copy(path, target.join("data")).map_err(|e| format!("no se pudo copiar el archivo: {e}"))?;
        let shown = clean_name(
            name.filter(|n| !n.trim().is_empty())
                .or_else(|| path.file_name().and_then(|n| n.to_str()))
                .unwrap_or("archivo"),
        );
        let info = json!({
            "id": id,
            "name": shown,
            "size": meta.len(),
            "mime": mime(&shown),
            "created": now,
            "expires": now + TTL_SECONDS,
        });
        std::fs::write(target.join("meta.json"), info.to_string())
            .map_err(|e| format!("no se pudo guardar la ficha del archivo: {e}"))?;
        Ok(info)
    })();
    if result.is_err() {
        let _ = std::fs::remove_dir_all(&target);
    }
    result
}

fn read_meta(entry: &Path) -> Option<Value> {
    let text = std::fs::read_to_string(entry.join("meta.json")).ok()?;
    serde_json::from_str(&text).ok()
}

/// Borra lo caducado (y lo que esté a medias o roto).
pub fn sweep(dir: &Path, now: u64) {
    let Ok(entries) = std::fs::read_dir(dir) else {
        return;
    };
    for e in entries.flatten() {
        let path = e.path();
        let name = e.file_name();
        if !name.to_str().is_some_and(valid_id) {
            continue;
        }
        let expired = match read_meta(&path) {
            Some(m) => m["expires"].as_u64().unwrap_or(0) <= now,
            // Sin ficha: o se está copiando ahora mismo, o se quedó a medias hace rato.
            None => e
                .metadata()
                .and_then(|m| m.modified())
                .ok()
                .and_then(|t| t.elapsed().ok())
                .is_some_and(|age| age.as_secs() > 3600),
        };
        if expired {
            let _ = std::fs::remove_dir_all(&path);
        }
    }
}

/// Las fichas vigentes, la más reciente primero.
pub fn list(dir: &Path, now: u64) -> Vec<Value> {
    sweep(dir, now);
    let mut out: Vec<Value> = std::fs::read_dir(dir)
        .into_iter()
        .flatten()
        .flatten()
        .filter(|e| e.file_name().to_str().is_some_and(valid_id))
        .filter_map(|e| read_meta(&e.path()))
        .collect();
    out.sort_by_key(|m| std::cmp::Reverse(m["created"].as_u64().unwrap_or(0)));
    out
}

/// La ficha y la ruta del archivo [id], si existe y no ha caducado.
pub fn get(dir: &Path, id: &str, now: u64) -> Option<(Value, PathBuf)> {
    if !valid_id(id) {
        return None;
    }
    let entry = dir.join(id);
    let meta = read_meta(&entry)?;
    if meta["expires"].as_u64().unwrap_or(0) <= now {
        let _ = std::fs::remove_dir_all(&entry);
        return None;
    }
    let data = entry.join("data");
    data.is_file().then_some((meta, data))
}

/// Borra el archivo [id]. Devuelve si existía.
pub fn remove(dir: &Path, id: &str) -> bool {
    valid_id(id) && std::fs::remove_dir_all(dir.join(id)).is_ok()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn temp(name: &str) -> PathBuf {
        let d = std::env::temp_dir().join(format!("jz-shared-{name}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&d);
        std::fs::create_dir_all(&d).unwrap();
        d
    }

    #[test]
    fn se_comparte_se_lista_y_caduca_a_los_diez_dias() {
        let root = temp("ttl");
        let src = root.join("app-debug.apk");
        std::fs::write(&src, b"hola").unwrap();
        let store = root.join("files");
        let info = share(&store, &src, None, 1_000).unwrap();
        assert_eq!(info["name"], "app-debug.apk");
        assert_eq!(info["size"], 4);
        assert_eq!(info["mime"], "application/vnd.android.package-archive");
        assert_eq!(info["expires"], 1_000 + 10 * 24 * 3600);
        let id = info["id"].as_str().unwrap().to_string();
        assert_eq!(list(&store, 2_000).len(), 1);
        let (_, data) = get(&store, &id, 2_000).unwrap();
        assert_eq!(std::fs::read(data).unwrap(), b"hola");
        // Al pasar los 10 días ya no está y se ha borrado del disco.
        assert!(get(&store, &id, 1_000 + TTL_SECONDS).is_none());
        assert!(!store.join(&id).exists());
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn no_se_comparten_carpetas_ni_rutas_raras() {
        let root = temp("dirs");
        assert!(share(&root.join("files"), &root, None, 1).is_err());
        assert!(get(&root, "../../etc/passwd", 1).is_none());
        assert!(!remove(&root, ".."));
        assert_eq!(clean_name("../../secreto.txt"), "secreto.txt");
        assert_eq!(clean_name(".bashrc"), "bashrc");
        let _ = std::fs::remove_dir_all(&root);
    }
}
