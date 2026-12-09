use std::path::{Path, PathBuf};
use std::process::Command;

fn main() {
    println!("cargo:rerun-if-changed=app.rc");
    let out_dir = PathBuf::from(std::env::var("OUT_DIR").expect("OUT_DIR"));
    let res_path = out_dir.join("app.res");

    if let Some(rc) = find_rc_exe() {
        let status = Command::new(&rc)
            .args(["/nologo", "/fo"])
            .arg(&res_path)
            .arg("app.rc")
            .status();
        match status {
            Ok(s) if s.success() && res_path.exists() => {
                println!("cargo:rustc-link-arg-bins={}", res_path.display());
            }
            Ok(s) => {
                println!("cargo:warning=rc.exe exited with {s}; VERSIONINFO omitted");
            }
            Err(e) => {
                println!("cargo:warning=failed to run rc.exe ({e}); VERSIONINFO omitted");
            }
        }
    } else {
        println!("cargo:warning=Windows SDK rc.exe not found; VERSIONINFO omitted");
    }
}

fn find_rc_exe() -> Option<PathBuf> {
    let kits_root = Path::new(r"C:\Program Files (x86)\Windows Kits\10\bin");
    if let Ok(entries) = std::fs::read_dir(kits_root) {
        let mut versions: Vec<PathBuf> = entries
            .flatten()
            .map(|e| e.path().join("x64").join("rc.exe"))
            .filter(|p| p.is_file())
            .collect();
        versions.sort();
        if let Some(latest) = versions.pop() {
            return Some(latest);
        }
    }
    Some(PathBuf::from("rc.exe"))
}
