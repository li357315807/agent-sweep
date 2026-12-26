fn main() {
    println!("cargo:rerun-if-changed=assets/agent-sweep.rc");
    println!("cargo:rerun-if-changed=assets/agent-sweep.ico");
    if std::env::var("CARGO_CFG_TARGET_OS").as_deref() == Ok("windows") {
        embed_resource::compile("assets/agent-sweep.rc", embed_resource::NONE)
            .manifest_required()
            .expect("failed to embed the Windows application icon");
    }
}
