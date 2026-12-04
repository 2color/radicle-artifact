//! `rad-artifact-node`: the artifact seeding daemon, run in the
//! foreground.
//!
//! This binary is a pure daemon: it binds the control socket and serves
//! until shut down. All lifecycle UX (detaching, log rotation, status,
//! stop) lives in the `rad-artifact` CLI, which spawns this binary and
//! drives it over the control socket.
//!
//! The node signs iroh traffic with its own Endpoint Key
//! (`<home>/artifacts/iroh.key`), created on first start. It never reads
//! the radicle keystore, so it never needs a passphrase.

use radicle::prelude::Profile;
use radicle_artifact_core::keys::{self, Created, EndpointId};
use radicle_artifact_node::node;

fn main() {
    match std::env::args().nth(1).as_deref() {
        Some("--version" | "-V") => {
            println!("rad-artifact-node {}", env!("CARGO_PKG_VERSION"));
            return;
        }
        Some("--help" | "-h") => {
            println!(
                "rad-artifact-node {}\n\nRuns the artifact seeding daemon in the foreground.\n\
                 Drive it with the rad-artifact CLI (`rad-artifact node ...`).\n\n\
                 RUST_LOG controls logging.",
                env!("CARGO_PKG_VERSION")
            );
            return;
        }
        Some(other) => {
            eprintln!("rad-artifact-node: unexpected argument '{other}' (takes none)");
            std::process::exit(2);
        }
        None => {}
    }
    if let Err(e) = run() {
        eprintln!("rad-artifact-node: {e}");
        std::process::exit(1);
    }
}

fn run() -> Result<(), Box<dyn std::error::Error>> {
    // JSON-format tracing to stderr, which the spawning CLI redirects
    // into node.log. Iroh uses tracing too, so this subscriber catches
    // both our events and iroh's, gated by RUST_LOG. Default keeps iroh
    // quiet and our own crates at info.
    let filter = tracing_subscriber::EnvFilter::try_from_default_env().unwrap_or_else(|_| {
        tracing_subscriber::EnvFilter::new(
            "warn,iroh=warn,iroh_blobs=warn,radicle_artifact_node=info,radicle_artifact_core=info",
        )
    });
    let _ = tracing_subscriber::fmt()
        .json()
        .with_env_filter(filter)
        .with_writer(std::io::stderr)
        .try_init();

    let profile = Profile::load()?;
    let home = profile.home.path().to_path_buf();
    let (secret, created) = keys::load_or_create_endpoint_key(&keys::endpoint_key_path(&home))?;
    let id = EndpointId::from(secret.public());
    const HINT: &str =
        "if you seeded before, run `rad-artifact reconcile --all-repos --prune` to replace old Locations";
    // Explicit target: this binary's own target (`rad_artifact_node`) is
    // not in the default filter, so the line would be dropped.
    match created {
        Created::No => {}
        Created::Missing => {
            tracing::info!(target: "radicle_artifact_node", "created Endpoint Key {id}; {HINT}")
        }
        Created::ReplacedInvalid => tracing::warn!(
            target: "radicle_artifact_node",
            "iroh.key was invalid; created a new Endpoint Key {id}; {HINT}"
        ),
    }

    let rt = tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        .build()?;
    rt.block_on(node::run(&home, secret))?;
    Ok(())
}
