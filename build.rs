//! Fuerza una nueva compilación cuando cambian las credenciales inyectadas.
//!
//! `option_env!` se evalúa en tiempo de compilación; sin estas declaraciones Cargo
//! puede reutilizar un artefacto anterior y dejar credenciales obsoletas en el binario.

fn main() {
    println!("cargo:rerun-if-env-changed=SILFO_TG_API_ID");
    println!("cargo:rerun-if-env-changed=SILFO_TG_API_HASH");
}
