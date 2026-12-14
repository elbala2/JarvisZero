//! JarvisZero: una capa común por debajo de Claude Code, Codex, Antigravity y OpenCode. Usa sus
//! aplicaciones de terminal (con la cuenta de cada una, no solo por API), les aplica la misma política
//! de permisos y, cuando una llega a su límite o deja de funcionar, pasa a la siguiente de la lista.

fn main() {
    let args: Vec<String> = std::env::args().skip(1).collect();
    std::process::exit(jarvis_zero::cli(&args));
}
