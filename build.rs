//! The receiver's decoder (src/win/ffdec.c) and the FFmpeg it links in statically, for Windows only: built once by
//! ffmpeg/build.sh into ffmpeg/out/TARGET, or found at LUCH_FFMPEG_DIR. Other systems build nothing here.

use std::path::PathBuf;

fn main() {
    println!("cargo:rerun-if-changed=build.rs");
    println!("cargo:rerun-if-changed=src/win/ffdec.c");
    println!("cargo:rerun-if-env-changed=LUCH_FFMPEG_DIR");
    if std::env::var("CARGO_CFG_TARGET_OS").as_deref() != Ok("windows") {
        return;
    }
    let target = std::env::var("TARGET").unwrap();
    let dir = match std::env::var_os("LUCH_FFMPEG_DIR") {
        Some(d) => PathBuf::from(d),
        None => PathBuf::from(std::env::var("CARGO_MANIFEST_DIR").unwrap())
            .join("ffmpeg")
            .join("out")
            .join(&target),
    };
    let lib = dir.join("lib");
    if !lib.join("libavcodec.a").exists() {
        panic!(
            "FFmpeg for {target} is not in {}: run `ffmpeg/build.sh {target}` first (or set LUCH_FFMPEG_DIR)",
            dir.display()
        );
    }
    println!(
        "cargo:rerun-if-changed={}",
        lib.join("libavcodec.a").display()
    );
    cc::Build::new()
        .file("src/win/ffdec.c")
        .include(dir.join("include"))
        .warnings(true)
        .compile("luchffdec");
    println!("cargo:rustc-link-search=native={}", lib.display());
    for l in ["avcodec", "dav1d", "avutil"] {
        println!("cargo:rustc-link-lib=static={l}");
    }
    for l in ["bcrypt", "ole32", "user32"] {
        println!("cargo:rustc-link-lib=dylib={l}");
    }
}
