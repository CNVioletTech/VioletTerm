use std::{env, path::PathBuf, process::Command};

fn main() {
    println!("cargo:rerun-if-changed=assets/windows.rc");
    println!("cargo:rerun-if-changed=assets/icon.ico");
    if env::var("CARGO_CFG_TARGET_OS").as_deref() != Ok("windows") {
        return;
    }
    let out = PathBuf::from(env::var("OUT_DIR").expect("OUT_DIR"));
    let obj = out.join("windows-icon.o");
    // 只嵌图标和版本信息，不再塞一份 manifest，免得和 gpui 自带的重复。
    let status = Command::new("windres")
        .args(["-I", "assets", "-i", "assets/windows.rc", "-o"])
        .arg(&obj)
        .args(["-O", "coff"])
        .status()
        .expect("找不到 windres，没法给 Windows 程序加图标");
    assert!(status.success(), "windres 编译资源失败");
    println!("cargo:rustc-link-arg-bin=violetterm={}", obj.display());
}
