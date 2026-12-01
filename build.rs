use std::env;
use std::fs;
use std::path::PathBuf;

fn main() {
    println!("cargo:rerun-if-changed=launch");
    println!("cargo:rerun-if-changed=launch/launch.local.json");

    if env::var("PROFILE").as_deref() != Ok("debug") {
        return;
    }

    let Ok(manifest_dir) = env::var("CARGO_MANIFEST_DIR") else {
        return;
    };
    let Ok(out_dir) = env::var("OUT_DIR") else {
        return;
    };

    // OUT_DIR 位于 <target>/debug/build/<crate>-<hash>/out，向上三级即 <target>/debug。
    let out_path = PathBuf::from(out_dir);
    let Some(debug_dir) = out_path.ancestors().nth(3) else {
        return;
    };
    if debug_dir.file_name().and_then(|n| n.to_str()) != Some("debug") {
        return;
    }

    let src = PathBuf::from(manifest_dir)
        .join("launch")
        .join("launch.local.json");
    let dest = debug_dir.join("launch.local.json");

    if src.is_file() {
        if let Err(err) = fs::copy(&src, &dest) {
            println!(
                "cargo:warning=failed to copy {} to {}: {err}",
                src.display(),
                dest.display()
            );
        }
    } else if dest.exists() {
        let _ = fs::remove_file(&dest);
    }
}
