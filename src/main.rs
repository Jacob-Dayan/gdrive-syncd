//! Entrypoint for the `gdrive-syncd` binary.

#[allow(deprecated)]
fn install_crypto_provider() {
    let _ = rustls::crypto::ring::default_provider().install_default();
}

fn main() {
    install_crypto_provider();
    println!("gdrive-syncd scaffolding ready");
}
