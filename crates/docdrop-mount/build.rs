// WinFsp's import library is vendored (winfsp-lib/, from the WinFsp 2.1 SDK as redistributed by
// the winfsp-sys crate), so building doesn't need WinFsp's optional "Developer" install. The DLL
// is delay-loaded: it lives in WinFsp's install folder, not on PATH, and `winfsp_wrs::init()`
// loads it from there before the first WinFsp call.
//
// The exes also get docdrop's icon and version details (assets/docdrop.rc).
fn main() {
    let dir = std::path::PathBuf::from(std::env::var("CARGO_MANIFEST_DIR").unwrap()).join("winfsp-lib");
    println!("cargo:rustc-link-search=native={}", dir.display());
    if std::env::var("CARGO_CFG_TARGET_OS").as_deref() == Ok("windows") {
        println!("cargo:rustc-link-lib=dylib=delayimp");
        println!("cargo:rustc-link-arg-bins=/DELAYLOAD:winfsp-x64.dll");

        let v = |k: &str| std::env::var(k).unwrap();
        let macros = [
            format!("VERSION_STR=\"{}\"", v("CARGO_PKG_VERSION")),
            format!("VER_MAJOR={}", v("CARGO_PKG_VERSION_MAJOR")),
            format!("VER_MINOR={}", v("CARGO_PKG_VERSION_MINOR")),
            format!("VER_PATCH={}", v("CARGO_PKG_VERSION_PATCH")),
        ];
        println!("cargo:rerun-if-changed=assets/docdrop.rc");
        println!("cargo:rerun-if-changed=assets/docdrop.ico");
        embed_resource::compile("assets/docdrop.rc", macros).manifest_optional().unwrap();
    }
}
