use std::path::{Path, PathBuf};

fn main() {
    if std::env::var("CARGO_CFG_TARGET_OS").as_deref() != Ok("windows") {
        return;
    }

    let manifest_dir =
        PathBuf::from(std::env::var("CARGO_MANIFEST_DIR").expect("CARGO_MANIFEST_DIR"));
    let ffmpeg_dir =
        manifest_dir.join("../../third_party/ffmpeg/ffmpeg-n9.1-latest-win64-lgpl-shared-9.1");

    println!("cargo:rerun-if-changed=build.rs");
    println!("cargo:rerun-if-changed=csrc/ffmpeg_h264.c");

    cc::Build::new()
        .file("csrc/ffmpeg_h264.c")
        .include(ffmpeg_dir.join("include"))
        .compile("ffmpeg_h264");

    println!(
        "cargo:rustc-link-search=native={}",
        ffmpeg_dir.join("lib").display()
    );
    println!("cargo:rustc-link-lib=avcodec");
    println!("cargo:rustc-link-lib=avutil");

    let out_dir = PathBuf::from(std::env::var("OUT_DIR").expect("OUT_DIR"));
    let bin_dir = ffmpeg_dir.join("bin");
    let dlls = [
        "avcodec-63.dll",
        "avutil-61.dll",
        "swresample-7.dll",
        "swscale-10.dll",
    ];

    // Copy into OUT_DIR (where unit test binaries may be placed) as well as
    // <target>/<profile> and <target>/<profile>/deps.
    for dll in dlls {
        let src = bin_dir.join(dll);
        if src.exists() {
            copy_if_newer(&src, &out_dir.join(dll));
        }
    }

    // Find the `<target>/<profile>` directory by walking up past the `build` directory
    // (works for both `build/<pkg>-<hash>/out` and `build/<pkg>/<hash>/out` layouts).
    let profile_dir = out_dir
        .ancestors()
        .find(|p| p.file_name().is_some_and(|n| n == "build"))
        .and_then(|build_dir| build_dir.parent())
        .or_else(|| out_dir.ancestors().nth(3));
    if let Some(profile_dir) = profile_dir {
        let deps_dir = profile_dir.join("deps");
        let _ = std::fs::create_dir_all(&deps_dir);

        for dll in dlls {
            let src = bin_dir.join(dll);
            if src.exists() {
                copy_if_newer(&src, &profile_dir.join(dll));
                copy_if_newer(&src, &deps_dir.join(dll));
            }
        }
    }
}

fn copy_if_newer(src: &Path, dst: &Path) {
    let should_copy = match (std::fs::metadata(src), std::fs::metadata(dst)) {
        (Ok(s), Ok(d)) => {
            s.len() != d.len()
                || s.modified().ok() > d.modified().ok()
        }
        (Ok(_), Err(_)) => true,
        _ => false,
    };
    if should_copy {
        let _ = std::fs::copy(src, dst);
    }
}
