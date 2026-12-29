//! Política de permisos común a todos los programas (la de `jarvis-confirm` de Jarvis): lo seguro se
//! permite, lo arriesgado se pregunta y lo catastrófico se deniega.
//!
//! Cada programa describe sus herramientas a su manera; antes de clasificarlas se traducen a la forma
//! de Claude Code (`Bash` con `command`, `Write` con `file_path`, `Read`…). Lo que no se reconoce
//! conserva un nombre propio y acaba preguntándose: nunca se permite por parecido.

use fancy_regex::Regex;
use serde_json::{Value, json};
use std::path::{Component, Path, PathBuf};
use std::sync::OnceLock;

const NEVER: &[&str] = &[
    r"\brm\s+(-\w*\s+)*-\w*r\w*\s+(-\w+\s+)*(/|~|\$HOME)(\s|/?\*?$|/?\s)", // rm -rf / o ~
    r"\bmkfs\b",
    r"\bdd\b.*\bof=/dev/",
    r":\(\)\s*\{.*\};\s*:",
    r">\s*/dev/(sd|nvme)",
];

const RISKY: &[&str] = &[
    r"\brm\b",
    r"\brmdir\b",
    r"\bunlink\b",
    r"\bshred\b",
    r"\btruncate\b",
    r"\bmv\b",
    r"\bsudo\b",
    r"\bpkexec\b",
    r"\bsu\b\s",
    r"\bdnf\b",
    r"\bapt(-get)?\b",
    r"\bpacman\b",
    r"\brpm\b\s+-[eiU]",
    r"\bflatpak\b\s+(un)?install",
    r"\bpip3?\b\s+(un)?install",
    r"\buv\b\s+pip",
    r"\bnpm\b\s+(i|install|uninstall)\b.*-g",
    r"\bsystemctl\b\s+(--user\s+)?(start|stop|restart|enable|disable|mask|poweroff|reboot|suspend|hibernate)",
    r"\b(shutdown|reboot|poweroff|halt)\b",
    r"\bloginctl\b\s+(terminate|kill)",
    r"\b(kill|pkill|killall)\b",
    r"\bchmod\b",
    r"\bchown\b",
    r"\bcrontab\b",
    r"\bgit\b\s+(push|reset|clean|checkout\s+--|rebase|commit)",
    r"\bfind\b.*\s-(delete|exec)\b",
    r"\bsed\b\s+(-\w*\s+)*-i",
    r"(^|[^<2&])>(?!&)(?!\s*/dev/null)\s*[^\s&|]",
    r"\btee\b",
    r"\bcurl\b.*\|\s*(ba|z)?sh",
    r"\bwget\b.*\|\s*(ba|z)?sh",
    r"\bnmcli\b.*\b(delete|down|off|modify)\b",
    // Código en línea de un intérprete o algo que acaba en una terminal: puede hacer cualquier cosa.
    r"\b(python[0-9.]*|perl|ruby|node|nodejs|deno|bun|php|lua)\b\s+(-\w+\s+)*-[ceE]\b",
    r"\beval\b",
    r"\|\s*(sudo\s+)?(ba|z|da|k|fi)?sh\b",
    r"\bhyprctl\b\s+dispatch\s+'?hl\.dsp\.exit",
    r"\bgsettings\b\s+set",
    r"\bkwriteconfig",
    // Ratón y teclado por libre: para eso está jarvis-control, que mira qué se pulsa y pregunta.
    r"\b(ydotoold?|dotoolc?|dotoold|wtype|wlrctl|xdotool)\b",
    r"hl\.dsp\.(send_shortcut|send_key_state|cursor)",
];

/// Lo «brusco»: aunque haya una aprobación reciente, esto siempre se vuelve a preguntar.
const ABRUPT: &[&str] = &[
    r"\brm\b",
    r"\brmdir\b",
    r"\bunlink\b",
    r"\bshred\b",
    r"\btruncate\b",
    r"\bsudo\b",
    r"\bpkexec\b",
    r"\bsu\b\s",
    r"\bdnf\b",
    r"\bapt(-get)?\b",
    r"\bpacman\b",
    r"\brpm\b\s+-[eiU]",
    r"\bflatpak\b\s+(un)?install",
    r"\bpip3?\b\s+(un)?install",
    r"\buv\b\s+pip",
    r"\bnpm\b\s+(i|install|uninstall)\b",
    r"\bsystemctl\b\s+(--user\s+)?(poweroff|reboot|suspend|hibernate|mask|disable)",
    r"\b(shutdown|reboot|poweroff|halt)\b",
    r"\bloginctl\b",
    r"\b(kill|pkill|killall)\b",
    r"\bchmod\b",
    r"\bchown\b",
    r"\bcrontab\b",
    r"\bgit\b\s+(push|reset|clean|checkout\s+--|rebase)",
    r"\bfind\b.*\s-delete\b",
    r"\bcurl\b.*\|\s*(ba|z)?sh",
    r"\bwget\b.*\|\s*(ba|z)?sh",
    r"\bhyprctl\b\s+dispatch\s+'?hl\.dsp\.exit",
    r"\bnmcli\b",
    r"\b(ydotoold?|dotoolc?|dotoold|wtype|wlrctl|xdotool)\b",
    r"hl\.dsp\.(send_shortcut|send_key_state|cursor)",
];

/// Trozos de orden que indican que se toca el filtro o la configuración de algún programa.
const TOUCHES_FILTER: &[&str] = &[
    "jarvis-zero",
    "JarvisZero",
    "/jarvis/crates/confirm",
    "/Jarvis/crates/confirm",
    "/.claude",
    "/.config/jarvis",
    "/.agents",
    "/.gemini",
    "/.codex",
    "opencode.json",
    "/.config/opencode",
];

const SAFE_TOOLS: &[&str] = &[
    "Read",
    "Glob",
    "Grep",
    "LS",
    "WebSearch",
    "WebFetch",
    "TodoWrite",
    "Task",
    "Agent",
    "NotebookRead",
    "BashOutput",
    "KillShell",
    "ToolSearch",
    "Skill",
];
const EDIT_TOOLS: &[&str] = &["Write", "Edit", "MultiEdit", "NotebookEdit"];

#[derive(Clone, Debug, PartialEq)]
pub enum Decision {
    Allow,
    /// Preguntar al usuario. `abrupt`: no vale una aprobación reciente.
    Ask {
        question: String,
        detail: String,
        abrupt: bool,
    },
    Deny(String),
}

/// Una llamada a una herramienta, ya en la forma de Claude Code.
#[derive(Clone, Debug, PartialEq)]
pub struct Call {
    pub tool: String,
    pub input: Value,
}

/// Dónde trabaja el modelo y qué no se toca nunca sin preguntar.
pub struct Scope {
    pub workspace: PathBuf,
    pub protected: Vec<PathBuf>,
}

impl Scope {
    pub fn new(workspace: &Path) -> Scope {
        let workspace = realpath(workspace, &workspace.to_string_lossy());
        let home = crate::config::home();
        let mut protected: Vec<PathBuf> = [
            ".claude",
            ".agents",
            ".codex",
            ".gemini",
            "opencode.json",
            ".opencode",
        ]
        .iter()
        .map(|p| workspace.join(p))
        .collect();
        protected.extend(
            [
                ".claude",
                ".gemini",
                ".codex",
                ".config/opencode",
                ".config/jarvis-zero",
                ".config/jarvis",
                ".local/share/jarvis/crates",
            ]
            .iter()
            .map(|p| home.join(p)),
        );
        // El propio programa (y su repositorio, si se ejecuta desde ahí).
        if let Ok(exe) = std::env::current_exe() {
            protected.push(exe.clone());
            if let Some(repo) = exe.ancestors().find(|a| a.join("Cargo.toml").is_file()) {
                protected.push(repo.to_path_buf());
            }
        }
        let protected = protected
            .iter()
            .map(|p| realpath(&workspace, &p.to_string_lossy()))
            .collect();
        Scope {
            workspace,
            protected,
        }
    }
}

fn regexes(
    patterns: &'static [&'static str],
    cell: &'static OnceLock<Vec<Regex>>,
) -> &'static [Regex] {
    cell.get_or_init(|| patterns.iter().filter_map(|p| Regex::new(p).ok()).collect())
}

fn matches(set: &[Regex], text: &str) -> bool {
    set.iter().any(|r| r.is_match(text).unwrap_or(false))
}

fn never() -> &'static [Regex] {
    static C: OnceLock<Vec<Regex>> = OnceLock::new();
    regexes(NEVER, &C)
}
fn risky() -> &'static [Regex] {
    static C: OnceLock<Vec<Regex>> = OnceLock::new();
    regexes(RISKY, &C)
}
fn abrupt() -> &'static [Regex] {
    static C: OnceLock<Vec<Regex>> = OnceLock::new();
    regexes(ABRUPT, &C)
}

/// Clasifica una llamada. `recently_approved`: el usuario aprobó algo hace poco (vale para lo
/// arriesgado pero no brusco, y nunca para lo protegido).
pub fn classify(call: &Call, scope: &Scope, recently_approved: bool) -> Decision {
    let tool = call.tool.as_str();
    let input = &call.input;
    if tool == CONNECTOR_TOOL {
        // Solo llegan aquí las que cambian algo: las de solo lectura las deja pasar el puente.
        let destructive = input["destructive"] != false;
        if recently_approved && !destructive {
            return Decision::Allow;
        }
        let what = input["toolTitle"]
            .as_str()
            .or(input["tool"].as_str())
            .unwrap_or("una herramienta");
        let title = input["title"].as_str().unwrap_or("un conector");
        return Decision::Ask {
            question: format!("Necesito permiso para usar «{what}» de {title}"),
            detail: input["arguments"].to_string().chars().take(400).collect(),
            abrupt: destructive,
        };
    }
    if SAFE_TOOLS.contains(&tool) || tool.starts_with("mcp__") {
        return Decision::Allow;
    }
    if EDIT_TOOLS.contains(&tool) {
        let raw = ["file_path", "notebook_path"]
            .iter()
            .filter_map(|k| input[*k].as_str())
            .find(|s| !s.is_empty())
            .unwrap_or("");
        let path = realpath(&scope.workspace, raw);
        let protected = scope.protected.iter().any(|q| path.starts_with(q));
        if !protected && path.starts_with(&scope.workspace) && path != scope.workspace {
            return Decision::Allow;
        }
        if !protected && recently_approved {
            return Decision::Allow;
        }
        let name = path
            .file_name()
            .map(|n| n.to_string_lossy().into_owned())
            .unwrap_or_default();
        return Decision::Ask {
            question: format!("Necesito permiso para modificar {name}"),
            detail: path.to_string_lossy().into(),
            abrupt: protected,
        };
    }
    if tool == "Bash" {
        let command = input["command"].as_str().unwrap_or("");
        if matches(never(), command) {
            return Decision::Deny("Bloqueado: es una orden catastrófica.".into());
        }
        if !matches(risky(), command) {
            return Decision::Allow;
        }
        let touches_filter = TOUCHES_FILTER.iter().any(|q| command.contains(q));
        let is_abrupt = touches_filter || matches(abrupt(), command);
        if recently_approved && !is_abrupt {
            return Decision::Allow;
        }
        let description = input["description"]
            .as_str()
            .unwrap_or("")
            .trim()
            .trim_end_matches('.');
        let question = if description.is_empty() {
            "Necesito permiso para ejecutar una orden".to_string()
        } else {
            format!("Necesito permiso para {}", lowercase_first(description))
        };
        return Decision::Ask {
            question,
            detail: command.chars().take(400).collect(),
            abrupt: is_abrupt,
        };
    }
    Decision::Ask {
        question: format!("Necesito permiso para usar la herramienta {tool}"),
        detail: input.to_string().chars().take(400).collect(),
        abrupt: true,
    }
}

fn lowercase_first(s: &str) -> String {
    let mut c = s.chars();
    match c.next() {
        Some(p) => p.to_lowercase().collect::<String>() + c.as_str(),
        None => String::new(),
    }
}

// ─────────────────────────── Traducciones ───────────────────────────

/// Entrada de un hook `PreToolUse` de Claude Code.
pub fn from_claude_hook(hook: &Value) -> Call {
    Call {
        tool: hook["tool_name"].as_str().unwrap_or("").to_string(),
        input: if hook["tool_input"].is_object() {
            hook["tool_input"].clone()
        } else {
            json!({})
        },
    }
}

/// Las llamadas del puente de conectores (`jarvis-zero mcp`) se clasifican con este nombre.
pub const CONNECTOR_TOOL: &str = "Conector";

/// Petición del puente de conectores: qué herramienta de qué conector, con qué argumentos.
pub fn from_connector(request: &Value) -> Call {
    Call {
        tool: CONNECTOR_TOOL.into(),
        input: if request.is_object() {
            request.clone()
        } else {
            json!({})
        },
    }
}

/// Herramientas del propio puente vistas desde un programa: ya pregunta el puente, así que el
/// programa no debe volver a preguntar. Se marcan como MCP de Claude (`mcp__conectores`).
fn bridge_call(name: &str, args: &Value) -> Option<Call> {
    let server = crate::connectors::SERVER;
    let ours = name
        .strip_prefix("mcp_")
        .unwrap_or(name)
        .starts_with(&format!("{server}_"))
        || (name == "call_mcp_tool"
            && [&args["serverName"], &args["server_name"], &args["server"]]
                .iter()
                .any(|v| *v == server));
    ours.then(|| Call {
        tool: format!("mcp__{server}"),
        input: args.clone(),
    })
}

/// Las herramientas del puente que usa un programa de OpenCode: `tools.conectores["x"]` o `tools.conectores.x`.
fn connector_calls(code: &str) -> Vec<String> {
    let prefix = format!("tools.{}", crate::connectors::SERVER);
    let mut out = Vec::new();
    for (i, _) in code.match_indices(&prefix) {
        let rest = code[i + prefix.len()..].trim_start();
        let name: String = if let Some(r) = rest.strip_prefix('[') {
            let r = r.trim_start();
            let quote = r.chars().next().filter(|c| matches!(c, '"' | '\'' | '`'));
            quote
                .map(|q| r[1..].chars().take_while(|c| *c != q).collect())
                .unwrap_or_default()
        } else if let Some(r) = rest.strip_prefix('.') {
            r.chars()
                .take_while(|c| c.is_ascii_alphanumeric() || *c == '_' || *c == '$')
                .collect()
        } else {
            String::new()
        };
        if !name.is_empty() && !out.contains(&name) {
            out.push(name);
        }
    }
    out
}

/// Herramientas de Antigravity que solo leen o esperan (los nombres cambian entre versiones).
const AGY_SAFE_TOOLS: &[&str] = &[
    "read_file",
    "view_file",
    "list_dir",
    "find_by_name",
    "grep_search",
    "search_web",
    "read_url_content",
    "command_status",
    "ask_question",
    "ask_permission",
    "ask_custom_permission",
    "list_permissions",
    "list_resources",
    "read_resource",
    "finish",
    "wait",
    "wait_5_seconds",
];
const AGY_EDIT_TOOLS: &[&str] = &[
    "write_file",
    "edit_file",
    "write_to_file",
    "replace_file_content",
    "multi_replace_file_content",
    "sed_file",
    "notebook_edit",
];

/// Entrada del hook `PreToolUse` de Antigravity (`toolCall.name`, `toolCall.args`).
pub fn from_antigravity_hook(hook: &Value) -> Call {
    let call = &hook["toolCall"];
    let name = call["name"].as_str().unwrap_or("");
    let args = if call["args"].is_object() {
        call["args"].clone()
    } else {
        json!({})
    };
    let text = |keys: &[&str]| {
        keys.iter()
            .filter_map(|k| args[*k].as_str())
            .find(|s| !s.is_empty())
            .unwrap_or("")
            .to_string()
    };
    if let Some(call) = bridge_call(name, &args) {
        return call;
    }
    if AGY_SAFE_TOOLS.contains(&name) {
        Call {
            tool: "Read".into(),
            input: args,
        }
    } else if AGY_EDIT_TOOLS.contains(&name) {
        Call {
            tool: "Write".into(),
            input: json!({"file_path": text(&["Path", "TargetFile", "AbsolutePath", "FilePath", "file_path"])}),
        }
    } else if name == "run_command" {
        Call {
            tool: "Bash".into(),
            input: json!({"command": text(&["CommandLine", "command"]), "description": text(&["toolSummary"])}),
        }
    } else {
        // `mcp__` es la marca de MCP de Claude, que se permite sola: aquí no se hereda.
        Call {
            tool: format!("agy:{name}"),
            input: args,
        }
    }
}

/// Petición `session/request_permission` de un agente ACP (OpenCode).
pub fn from_acp_permission(params: &Value) -> Call {
    let call = &params["toolCall"];
    let raw = &call["rawInput"];
    let text = |keys: &[&str]| {
        keys.iter()
            .filter_map(|k| raw[*k].as_str())
            .find(|s| !s.is_empty())
            .map(String::from)
    };
    let name = call["name"]
        .as_str()
        .or(call["title"].as_str())
        .unwrap_or("");
    if let Some(c) = bridge_call(name, raw) {
        return c;
    }
    // OpenCode 2 llama a los conectores desde un programa corto (`execute` con `code`). Ese programa
    // podría hacer más cosas, así que no pasa solo: se pregunta, pero diciendo qué conectores usa.
    if name == "execute"
        && let Some(code) = raw["code"].as_str()
    {
        let used = connector_calls(code);
        if !used.is_empty() {
            return from_connector(
                &json!({"title": "los conectores", "toolTitle": used.join(", "), "arguments": code, "destructive": true}),
            );
        }
    }
    match call["kind"].as_str() {
        Some("read" | "search" | "fetch" | "think") => Call {
            tool: "Read".into(),
            input: raw.clone(),
        },
        Some("execute") => Call {
            tool: "Bash".into(),
            input: json!({"command": text(&["command", "cmd"]).unwrap_or_default(), "description": text(&["description"]).unwrap_or_default()}),
        },
        Some("edit" | "delete" | "move") => {
            // Sin ruta queda vacía: se resuelve a la carpeta de trabajo misma, que no se aprueba sola.
            let path = text(&["path", "filePath", "file_path"])
                .or_else(|| call["locations"][0]["path"].as_str().map(String::from))
                .unwrap_or_default();
            Call {
                tool: "Write".into(),
                input: json!({"file_path": path}),
            }
        }
        _ => Call {
            tool: format!(
                "acp:{}",
                call["name"]
                    .as_str()
                    .or(call["title"].as_str())
                    .unwrap_or("?")
            ),
            input: raw.clone(),
        },
    }
}

/// Petición de aprobación del app-server de Codex. Los cambios de archivos que pide Codex son siempre
/// fuera de su espacio de trabajo (dentro no pregunta), así que se preguntan.
pub fn from_codex_approval(method: &str, params: &Value) -> Call {
    match method {
        "item/commandExecution/requestApproval" => {
            let command = params["command"]
                .as_str()
                .or(params["item"]["command"].as_str())
                .unwrap_or("");
            Call {
                tool: "Bash".into(),
                input: json!({"command": command, "description": params["reason"].as_str().unwrap_or("")}),
            }
        }
        _ => Call {
            tool: "codex:fileChange".into(),
            input: json!({"grantRoot": params["grantRoot"], "reason": params["reason"]}),
        },
    }
}

// ─────────────────────────── Rutas ───────────────────────────

/// Como `realpath`, aunque el archivo aún no exista. Sigue también los enlaces rotos (escribir en
/// ellos crea su destino). Las rutas relativas lo son a `base`.
pub fn realpath(base: &Path, p: &str) -> PathBuf {
    realpath_depth(base, p, 0)
}

fn realpath_depth(base: &Path, p: &str, depth: u32) -> PathBuf {
    let home = crate::config::home();
    let mut path = if let Some(rest) = p.strip_prefix("~/") {
        home.join(rest)
    } else if p == "~" {
        home
    } else {
        PathBuf::from(p)
    };
    if path.is_relative() {
        path = base.join(path);
    }
    let mut norm = PathBuf::new();
    for c in path.components() {
        match c {
            Component::ParentDir => {
                norm.pop();
            }
            Component::CurDir => {}
            other => norm.push(other.as_os_str()),
        }
    }
    // Un enlace roto en la ruta: se sigue a mano (con tope por si hay bucles).
    let mut probe = norm.clone();
    let mut rest: Vec<std::ffi::OsString> = Vec::new();
    loop {
        if let Ok(meta) = probe.symlink_metadata() {
            if meta.is_symlink() && !probe.exists() {
                if depth > 16 {
                    return PathBuf::from("/");
                }
                let target = std::fs::read_link(&probe).unwrap_or_default();
                let mut resolved = if target.is_absolute() {
                    target
                } else {
                    probe.parent().unwrap_or(Path::new("/")).join(target)
                };
                for n in rest.iter().rev() {
                    resolved.push(n);
                }
                return realpath_depth(base, &resolved.to_string_lossy(), depth + 1);
            }
            break;
        }
        match probe.file_name() {
            Some(n) => rest.push(n.to_os_string()),
            None => break,
        }
        if !probe.pop() {
            break;
        }
    }
    let mut existing = norm;
    let mut pending: Vec<std::ffi::OsString> = Vec::new();
    while !existing.exists() {
        match existing.file_name() {
            Some(n) => pending.push(n.to_os_string()),
            None => break,
        }
        if !existing.pop() {
            break;
        }
    }
    let mut res = std::fs::canonicalize(&existing).unwrap_or(existing);
    for n in pending.into_iter().rev() {
        res.push(n);
    }
    res
}

#[cfg(test)]
mod tests {
    use super::*;

    fn scope() -> (Scope, PathBuf) {
        let root = std::env::temp_dir().join(format!("jz-policy-{}", std::process::id()));
        let ws = root.join("ws");
        std::fs::create_dir_all(&ws).unwrap();
        // El espacio de trabajo puede ser un enlace (como `~/.local/share/jarvis` → repositorio).
        let link = root.join("enlace");
        let _ = std::os::unix::fs::symlink(&ws, &link);
        (Scope::new(&link), ws)
    }

    fn bash(c: &str) -> Call {
        Call {
            tool: "Bash".into(),
            input: json!({"command": c, "description": "Borrar la carpeta build."}),
        }
    }

    #[test]
    fn ordenes_seguras_arriesgadas_y_catastroficas() {
        let (s, _) = scope();
        assert_eq!(classify(&bash("ls -la"), &s, false), Decision::Allow);
        assert!(matches!(
            classify(&bash("rm -rf /"), &s, false),
            Decision::Deny(_)
        ));
        match classify(&bash("rm -rf build"), &s, false) {
            Decision::Ask {
                question,
                detail,
                abrupt,
            } => {
                assert_eq!(question, "Necesito permiso para borrar la carpeta build");
                assert_eq!(detail, "rm -rf build");
                assert!(abrupt);
            }
            other => panic!("{other:?}"),
        }
        assert_eq!(
            classify(&bash("git commit -m x"), &s, true),
            Decision::Allow,
            "arriesgado pero no brusco: vale lo aprobado"
        );
        assert!(
            matches!(classify(&bash("rm x"), &s, true), Decision::Ask { .. }),
            "lo brusco se vuelve a preguntar"
        );
    }

    #[test]
    fn escribir_dentro_del_espacio_de_trabajo_aunque_sea_un_enlace() {
        let (s, ws) = scope();
        let write = |p: &str| Call {
            tool: "Write".into(),
            input: json!({"file_path": p}),
        };
        assert_eq!(
            classify(&write(&ws.join("nota.txt").to_string_lossy()), &s, false),
            Decision::Allow
        );
        assert_eq!(
            classify(&write("relativa.txt"), &s, false),
            Decision::Allow,
            "relativa al espacio de trabajo"
        );
        assert!(matches!(
            classify(&write("/etc/hosts"), &s, false),
            Decision::Ask { .. }
        ));
        assert!(
            matches!(
                classify(&write(".claude/settings.json"), &s, true),
                Decision::Ask { abrupt: true, .. }
            ),
            "protegido"
        );
        assert!(
            matches!(classify(&write(""), &s, false), Decision::Ask { .. }),
            "sin ruta no se aprueba"
        );
        assert!(matches!(
            classify(&write("../fuera.txt"), &s, false),
            Decision::Ask { .. }
        ));
    }

    #[test]
    fn lo_desconocido_se_pregunta() {
        let (s, _) = scope();
        assert!(matches!(
            classify(
                &Call {
                    tool: "agy:raro".into(),
                    input: json!({})
                },
                &s,
                true
            ),
            Decision::Ask { .. }
        ));
        assert_eq!(
            classify(
                &Call {
                    tool: "Read".into(),
                    input: json!({})
                },
                &s,
                false
            ),
            Decision::Allow
        );
    }

    #[test]
    fn traduce_cada_programa() {
        let agy = from_antigravity_hook(
            &json!({"toolCall": {"name": "run_command", "args": {"CommandLine": "ls", "toolSummary": "Listar"}}}),
        );
        assert_eq!(
            agy,
            Call {
                tool: "Bash".into(),
                input: json!({"command": "ls", "description": "Listar"})
            }
        );
        assert_eq!(
            from_antigravity_hook(
                &json!({"toolCall": {"name": "write_file", "args": {"Path": "/a"}}})
            )
            .input["file_path"],
            "/a"
        );
        assert!(
            !from_antigravity_hook(&json!({"toolCall": {"name": "mcp_x"}}))
                .tool
                .starts_with("mcp__")
        );
        // Formatos reales de opencode 2.4.3.
        let oc = from_acp_permission(
            &json!({"toolCall": {"kind": "execute", "rawInput": {"command": "touch /tmp/x"}}}),
        );
        assert_eq!(oc.tool, "Bash");
        let edit = from_acp_permission(
            &json!({"toolCall": {"kind": "edit", "rawInput": {"oldString": "a"}, "locations": [{"path": "/w/n.txt"}]}}),
        );
        assert_eq!(edit.input["file_path"], "/w/n.txt");
        assert!(
            from_acp_permission(&json!({"toolCall": {"kind": "other", "name": "x"}}))
                .tool
                .starts_with("acp:")
        );
        let codex = from_codex_approval(
            "item/commandExecution/requestApproval",
            &json!({"command": "rm a", "reason": "borrar a"}),
        );
        assert_eq!(codex.input["command"], "rm a");
        assert!(
            from_codex_approval("item/fileChange/requestApproval", &json!({}))
                .tool
                .starts_with("codex:")
        );
    }
    #[test]
    fn las_herramientas_del_puente_no_se_preguntan_dos_veces() {
        // Claude: `mcp__conectores__…` ya pasa. Antigravity y ACP con el nombre del servidor delante, también.
        assert_eq!(
            from_antigravity_hook(&json!({"toolCall": {"name": "mcp_conectores_notion__search"}}))
                .tool,
            "mcp__conectores"
        );
        assert_eq!(
            from_acp_permission(
                &json!({"toolCall": {"name": "conectores_notion__search", "rawInput": {}}})
            )
            .tool,
            "mcp__conectores"
        );
        assert!(
            from_antigravity_hook(&json!({"toolCall": {"name": "mcp_otro_x"}}))
                .tool
                .starts_with("agy:")
        );
        // OpenCode 2: el programa que llama al puente se pregunta, diciendo qué conectores usa.
        let code = r#"const a = await tools.conectores["notion__search"]({q: 1}); await tools.conectores.linear__list(); await tools.conectores['notion__search']()"#;
        let call = from_acp_permission(
            &json!({"toolCall": {"name": "execute", "kind": "other", "rawInput": {"code": code}}}),
        );
        assert_eq!(call.tool, CONNECTOR_TOOL);
        assert_eq!(call.input["toolTitle"], "notion__search, linear__list");
        let scope = Scope::new(Path::new("/tmp"));
        assert!(
            matches!(
                classify(&call, &scope, true),
                Decision::Ask { abrupt: true, .. }
            ),
            "siempre se pregunta"
        );
        assert!(matches!(
            classify(
                &from_connector(&json!({"tool": "x", "destructive": false})),
                &scope,
                true
            ),
            Decision::Allow
        ));
        assert!(matches!(
            classify(
                &from_connector(&json!({"tool": "x", "destructive": false})),
                &scope,
                false
            ),
            Decision::Ask { abrupt: false, .. }
        ));
    }
}
