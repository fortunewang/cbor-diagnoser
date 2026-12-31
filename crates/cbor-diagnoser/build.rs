//! Embeds the Windows icon and version resource into the executable.
//!
//! On Windows this links `assets/app.rc` (compiled with `rc.exe` through
//! `embed-resource`) into the binary, which is what gives the built program
//! its Explorer icon and the window/taskbar icon GPUI picks up at startup.

fn main() {
    println!("cargo:rerun-if-changed=build.rs");
    println!("cargo:rerun-if-changed=assets/app.rc");
    println!("cargo:rerun-if-changed=assets/icon.ico");

    if std::env::var("CARGO_CFG_TARGET_OS").as_deref() != Ok("windows") {
        return;
    }

    match embed_resource::compile("assets/app.rc", embed_resource::ParamsIncludeDirs(["assets"])) {
        embed_resource::CompilationResult::Ok => {}
        other => panic!("failed to embed assets/app.rc into cbor-diagnoser: {other}"),
    }
}
