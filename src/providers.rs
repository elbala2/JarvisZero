//! Proveedores: qué programas hay instalados y con sesión iniciada, qué modelos ofrece cada uno,
//! instalarlos e iniciar sesión, y las claves de API (en el llavero, `secret-tool`, servicio
//! `jarvis`, atributo `provider`: donde las busca [`crate::engine::apply_keys`]).
//!
//! `jarvis-zero providers …` (con `--json`, para la ventana de ajustes de Jarvis).

use serde_json::{Value, json};
use std::io::{Read, Write};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};

pub struct Provider {
    pub id: &'static str,
    pub program: &'static str,
    install: &'static str,
    /// Vacío en los de clave de API: no hay sesión que iniciar.
    login: &'static str,
}

const CLAUDE: &str = "curl -fsSL https://claude.ai/install.sh | bash";
const CODEX: &str = "curl -fsSL https://chatgpt.com/codex/install.sh | sh";
const AGY: &str = "curl -fsSL https://antigravity.google/cli/install.sh | bash";
const OPENCODE: &str = "curl -fsSL https://opencode.ai/v2/install | bash";

pub const PROVIDERS: &[Provider] = &[
    Provider {
        id: "claude",
        program: "claude",
        install: CLAUDE,
        login: "claude auth login",
    },
    Provider {
        id: "claude-api",
        program: "claude",
        install: CLAUDE,
        login: "",
    },
    Provider {
        id: "codex",
        program: "codex",
        install: CODEX,
        login: "codex login",
    },
    Provider {
        id: "codex-api",
        program: "codex",
        install: CODEX,
        login: "",
    },
    Provider {
        id: "antigravity",
        program: "agy",
        install: AGY,
        login: "agy",
    },
    Provider {
        id: "antigravity-api",
        program: "agy",
        install: AGY,
        login: "",
    },
    Provider {
        id: "opencode",
        program: "opencode",
        install: OPENCODE,
        login: "opencode auth login",
    },
];

pub fn find(id: &str) -> Option<&'static Provider> {
    PROVIDERS.iter().find(|p| p.id == id)
}

/// La ruta del programa, si está instalado.
fn binary(program: &str) -> Option<PathBuf> {
    let p = crate::config::which(program);
    p.is_file().then_some(p)
}

pub fn read_key(id: &str) -> Option<String> {
    let out = Command::new("secret-tool")
        .args(["lookup", "service", "jarvis", "provider", id])
        .stdin(Stdio::null())
        .stderr(Stdio::null())
        .output()
        .ok()?;
    let key = String::from_utf8_lossy(&out.stdout).trim().to_string();
    (out.status.success() && !key.is_empty()).then_some(key)
}

/// Lo único de la clave que sale de aquí: el principio y el final, y solo si es larga.
pub fn mask(key: &str) -> String {
    let chars: Vec<char> = key.chars().collect();
    if chars.len() < 16 {
        return "••••••••".into();
    }
    let (start, end): (String, String) = (
        chars[..4].iter().collect(),
        chars[chars.len() - 4..].iter().collect(),
    );
    format!("{start}••••••••{end}")
}

/// Pregunta al propio programa si hay sesión iniciada (con un tope de tiempo).
fn logged_in(program: &str, path: &Path) -> bool {
    let args: &[&str] = match program {
        "claude" => &["auth", "status"],
        "codex" => &["login", "status"],
        "agy" => &["models"],
        _ => &["auth", "list"],
    };
    let Ok(out) = Command::new("timeout")
        .arg("20")
        .arg(path)
        .args(args)
        .stdin(Stdio::null())
        .output()
    else {
        return false;
    };
    let text = format!(
        "{}{}",
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr)
    )
    .to_lowercase();
    out.status.success()
        && !text.trim().is_empty()
        && ![
            "not logged in",
            "authentication required",
            "\"loggedin\": false",
        ]
        .iter()
        .any(|n| text.contains(n))
}

/// Todos los proveedores con su estado (se comprueban a la vez).
pub fn list() -> Vec<Value> {
    std::thread::scope(|scope| {
        let checks: Vec<_> = PROVIDERS
            .iter()
            .map(|p| {
                scope.spawn(move || {
                    let path = binary(p.program);
                    let key = if p.login.is_empty() { read_key(p.id) } else { None };
                    let connected = match &path {
                        Some(path) if !p.login.is_empty() => logged_in(p.program, path),
                        Some(_) => key.is_some(),
                        None => false,
                    };
                    json!({"id": p.id, "program": p.program, "api": p.login.is_empty(), "installed": path.is_some(), "connected": connected, "key": key.map(|k| mask(&k))})
                })
            })
            .collect();
        checks.into_iter().filter_map(|c| c.join().ok()).collect()
    })
}

/// Salida de `<programa> models` (con tope de tiempo), o vacía si falla.
fn ask_models(program: &str) -> String {
    let Some(path) = binary(program) else {
        return String::new();
    };
    Command::new("timeout")
        .arg("30")
        .arg(path)
        .arg("models")
        .current_dir(crate::config::home())
        .stdin(Stdio::null())
        .stderr(Stdio::null())
        .output()
        .ok()
        .filter(|o| o.status.success())
        .map(|o| String::from_utf8_lossy(&o.stdout).into_owned())
        .unwrap_or_default()
}

/// `agy models` da «id<tab>nombre» y `opencode models` solo «proveedor/id»; el resto son avisos.
pub fn parse_models(text: &str) -> Vec<(String, String)> {
    text.lines()
        .filter_map(|line| {
            let (id, name) = line
                .trim()
                .split_once('\t')
                .unwrap_or((line.trim(), line.trim()));
            (!id.is_empty() && !id.contains(' ')).then(|| (id.to_string(), name.trim().to_string()))
        })
        .collect()
}

/// Los de la lista que Codex deja en su caché (los ocultos no se ofrecen).
pub fn codex_models(cache: &str) -> Vec<(String, String)> {
    let cache: Value = serde_json::from_str(cache).unwrap_or(Value::Null);
    cache["models"]
        .as_array()
        .into_iter()
        .flatten()
        .filter(|m| m["visibility"] == "list")
        .filter_map(|m| {
            let id = m["slug"].as_str()?;
            Some((
                id.to_string(),
                m["display_name"].as_str().unwrap_or(id).to_string(),
            ))
        })
        .collect()
}

/// Modelos que se pueden elegir en un proveedor.
pub fn models(id: &str) -> Vec<(String, String)> {
    match find(id).map(|p| p.program) {
        // Claude Code no los lista: se ofrecen sus alias, que apuntan siempre al último de cada familia.
        Some("claude") => ["fable", "opus", "sonnet", "haiku"]
            .map(|m| {
                (
                    m.to_string(),
                    format!("{}{}", m[..1].to_uppercase(), &m[1..]),
                )
            })
            .to_vec(),
        Some("codex") => codex_models(
            &std::fs::read_to_string(crate::config::home().join(".codex/models_cache.json"))
                .unwrap_or_default(),
        ),
        Some(program) => parse_models(&ask_models(program)),
        None => Vec::new(),
    }
}

/// Lo que se ejecuta en `setup`: instalar si falta y, si hay sesión que iniciar, iniciarla.
pub fn setup_script(p: &Provider) -> String {
    let login = if p.login.is_empty() { "true" } else { p.login };
    format!(
        "export PATH=\"$HOME/.local/bin:$HOME/.opencode/bin:$PATH\"; set -o pipefail; \
         {{ command -v {program} >/dev/null || {{ {install}; }}; }} && {login}; \
         echo; read -r -p '[Intro / Enter] ' _",
        program = p.program,
        install = p.install,
    )
}

/// Guarda la clave en el llavero; vacía, la borra. La clave llega por la entrada estándar.
pub fn save_key(id: &str, key: &str) -> Result<(), String> {
    if !find(id).is_some_and(|p| p.login.is_empty()) {
        return Err(format!("«{id}» no usa clave de API"));
    }
    let attributes = ["service", "jarvis", "provider", id];
    let key = key.trim();
    let done = if key.is_empty() {
        Command::new("secret-tool")
            .arg("clear")
            .args(attributes)
            .status()
    } else {
        Command::new("secret-tool")
            .args(["store", "--label=Jarvis API key"])
            .args(attributes)
            .stdin(Stdio::piped())
            .spawn()
            .and_then(|mut child| {
                child
                    .stdin
                    .take()
                    .map(|mut s| s.write_all(key.as_bytes()))
                    .transpose()?;
                child.wait()
            })
    };
    match done {
        Ok(s) if s.success() => Ok(()),
        _ => Err("no se pudo guardar en el llavero".into()),
    }
}

/// La orden que inicia sesión en ese proveedor sin terminal: escribe una dirección que se abre en
/// cualquier navegador y, según el programa, da un código o lo espera por la entrada estándar.
/// `None`: solo se puede desde una terminal del equipo (OpenCode y Antigravity) o no tiene sesión.
pub fn remote_login(id: &str) -> Option<(&'static str, &'static [&'static str])> {
    match id {
        "claude" => Some(("claude", &["auth", "login"])),
        "codex" => Some(("codex", &["login", "--device-auth"])),
        _ => None,
    }
}

/// Lo que ha escrito hasta ahora un inicio de sesión de [`remote_login`].
#[derive(Clone, Debug, Default, PartialEq)]
pub struct LoginPrompt {
    /// Donde el usuario entra con su cuenta.
    pub url: Option<String>,
    /// El código que tiene que escribir allí (Codex).
    pub code: Option<String>,
    /// La página le da un código que hay que devolver al programa (Claude).
    pub needs_code: bool,
}

pub fn parse_login(text: &str) -> LoginPrompt {
    let mut clean = String::new();
    let mut chars = text.chars();
    while let Some(c) = chars.next() {
        if c == '\u{1b}' {
            // Secuencias CSI (colores): hasta su letra final.
            if chars.next() == Some('[') {
                for c in chars.by_ref() {
                    if c.is_ascii_alphabetic() {
                        break;
                    }
                }
            }
        } else {
            clean.push(c);
        }
    }
    let is_code = |w: &str| {
        w.split_once('-').is_some_and(|(a, b)| {
            a.len() == 4
                && (4..=6).contains(&b.len())
                && w.chars().all(|c| c == '-' || c.is_ascii_uppercase() || c.is_ascii_digit())
        })
    };
    LoginPrompt {
        url: clean
            .split_whitespace()
            .find(|w| w.starts_with("https://"))
            .map(String::from),
        code: clean.split_whitespace().find(|w| is_code(w)).map(String::from),
        needs_code: clean.contains("Paste code"),
    }
}

/// La ruta del programa de un proveedor.
pub fn program_path(program: &str) -> Option<PathBuf> {
    binary(program)
}

const HELP: &str = "Uso: jarvis-zero providers <orden> [--json]
  list               Los proveedores: instalado, con sesión, clave (enmascarada)
  models <id>        Los modelos que se pueden elegir en ese proveedor
  setup <id>         Lo instala si falta e inicia sesión (en esta terminal)
  key <id>           Guarda la clave de API que llega por la entrada estándar (vacía: la borra)";

/// `jarvis-zero providers …`. Con `--json` contesta siempre un objeto con `ok` (y `error`).
pub fn command(args: &[String]) -> i32 {
    let as_json = args.iter().any(|a| a == "--json");
    let positional: Vec<&str> = args
        .iter()
        .filter(|a| !a.starts_with("--"))
        .map(String::as_str)
        .collect();
    let id = positional.get(1).copied().unwrap_or("");
    let result: Result<Value, String> = match positional.first().copied() {
        Some("list") => Ok(json!({"providers": list()})),
        Some("models") => match find(id) {
            Some(_) => Ok(
                json!({"models": models(id).into_iter().map(|(value, label)| json!({"value": value, "label": label})).collect::<Vec<_>>()}),
            ),
            None => Err(format!("proveedor desconocido: {id}")),
        },
        Some("setup") => match find(id) {
            Some(p) => {
                let status = Command::new("bash").args(["-c", &setup_script(p)]).status();
                return if status.is_ok_and(|s| s.success()) {
                    0
                } else {
                    1
                };
            }
            None => Err(format!("proveedor desconocido: {id}")),
        },
        Some("key") => {
            let mut key = String::new();
            let _ = std::io::stdin().take(64 * 1024).read_to_string(&mut key);
            save_key(id, &key).map(|_| json!({}))
        }
        _ => {
            if !as_json {
                println!("{HELP}");
            }
            Err("orden desconocida".into())
        }
    };
    match (result, as_json) {
        (Ok(mut v), true) => {
            v["ok"] = true.into();
            println!("{v}");
            0
        }
        (Err(e), true) => {
            println!("{}", json!({"ok": false, "error": e}));
            1
        }
        (Ok(v), false) => {
            if let Some(rows) = v["providers"].as_array() {
                for r in rows {
                    let state = if r["connected"] == true {
                        "conectado"
                    } else if r["installed"] == true {
                        "sin sesión"
                    } else {
                        "no instalado"
                    };
                    println!("{:<18} {state}", r["id"].as_str().unwrap_or(""));
                }
            } else if let Some(rows) = v["models"].as_array() {
                for r in rows {
                    println!(
                        "{:<40} {}",
                        r["value"].as_str().unwrap_or(""),
                        r["label"].as_str().unwrap_or("")
                    );
                }
            } else {
                println!("Hecho.");
            }
            0
        }
        (Err(e), false) => {
            if e != "orden desconocida" {
                eprintln!("jarvis-zero: {e}");
            }
            1
        }
    }
}

#[cfg(test)]
mod tests {
    #[test]
    fn lee_los_modelos_sin_los_avisos() {
        let found = super::parse_models(
            "Fetching available models...\ngem-high\tGem (High)\nopencode/big-pickle\n",
        );
        assert_eq!(
            found,
            [
                ("gem-high".into(), "Gem (High)".into()),
                ("opencode/big-pickle".into(), "opencode/big-pickle".into())
            ]
        );
        let cache = r#"{"models":[{"slug":"a","display_name":"A","visibility":"list"},{"slug":"b","visibility":"hide"}]}"#;
        assert_eq!(
            super::codex_models(cache),
            [("a".to_string(), "A".to_string())]
        );
        assert_eq!(super::models("claude-api")[1].0, "opus");
        assert!(super::models("otro").is_empty());
    }

    #[test]
    fn lee_lo_que_pide_un_inicio_de_sesion() {
        let p = super::parse_login("Opening browser to sign in…\nIf the browser didn't open, visit:\nhttps://claude.ai/oauth/authorize?x=1\nPaste code here if prompted > ");
        assert_eq!((p.url.as_deref(), p.code, p.needs_code), (Some("https://claude.ai/oauth/authorize?x=1"), None, true));
        let p = super::parse_login("1. Open this link\n   \u{1b}[94mhttps://auth.openai.com/codex/device\u{1b}[0m\n2. Enter this one-time code \u{1b}[90m(expires in 15 minutes)\u{1b}[0m\n   \u{1b}[94mAB12-CD34E\u{1b}[0m\n");
        assert_eq!((p.url.as_deref(), p.code.as_deref(), p.needs_code), (Some("https://auth.openai.com/codex/device"), Some("AB12-CD34E"), false));
        assert!(super::remote_login("opencode").is_none() && super::remote_login("claude-api").is_none());
    }

    #[test]
    fn la_clave_no_sale_entera() {
        assert_eq!(super::mask("sk-abcdefghijklmnop-WXYZ"), "sk-a••••••••WXYZ");
        assert_eq!(super::mask("corta"), "••••••••");
        assert!(
            super::save_key("codex", "x").is_err(),
            "los de cuenta no tienen clave"
        );
    }

    #[test]
    fn el_guion_solo_inicia_sesion_donde_la_hay() {
        assert!(super::setup_script(super::find("codex").unwrap()).contains("&& codex login;"));
        assert!(super::setup_script(super::find("codex-api").unwrap()).contains("&& true;"));
        assert!(super::find("otro").is_none());
    }
}
