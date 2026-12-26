//! The receiver's decoder (src/win/ffdec.c) and the FFmpeg it links in statically, for Windows only: built once by
//! ffmpeg/build.sh into ffmpeg/out/TARGET, or found at LUCH_FFMPEG_DIR. And luch-win.exe's icon and version
//! (Explorer, the Start menu and the notifications call it Luch). Other systems build nothing here.

use std::path::PathBuf;

fn main() {
    println!("cargo:rerun-if-changed=build.rs");
    println!("cargo:rerun-if-changed=src/win/ffdec.c");
    println!("cargo:rerun-if-changed=src/win/conv.c");
    println!("cargo:rerun-if-changed=src/win/conv.h");
    println!("cargo:rerun-if-env-changed=LUCH_FFMPEG_DIR");
    if std::env::var("CARGO_CFG_TARGET_OS").as_deref() != Ok("windows") {
        return;
    }
    resources();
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
    // The converter (win/conv.rs): luchd's conv.c, as it is.
    cc::Build::new()
        .file("src/win/conv.c")
        .include(dir.join("include"))
        .include("src/win")
        .warnings(false)
        .compile("luchconv");
    game_dll();
    println!("cargo:rustc-link-search=native={}", lib.display());
    for l in [
        "avformat",
        "avcodec",
        "swscale",
        "swresample",
        "dav1d",
        "openh264",
        "avutil",
        "z",
    ] {
        println!("cargo:rustc-link-lib=static={l}");
    }
    // OpenH264's C++ runtime, from the cross compiler's own (linked in, not bundled: rustc does not search its paths).
    println!("cargo:rustc-link-lib=static:-bundle=stdc++");
    // Media Foundation's encoders (h264_mf, hevc_mf, av1_mf).
    for l in ["bcrypt", "ole32", "user32", "mfplat", "mfuuid", "strmiids"] {
        println!("cargo:rustc-link-lib=dylib={l}");
    }
}

/// The DLL that goes into a game (src/win/game/hook.cpp), carried inside luch-win.exe (game/direct.rs), and the size
/// of the section it shares with Luch, for a test (LUCH_SECTION).
fn game_dll() {
    for f in ["hook.cpp", "section.h", "shader.hlsl", "vulkan.h"] {
        println!("cargo:rerun-if-changed=src/win/game/{f}");
    }
    let out = PathBuf::from(std::env::var("OUT_DIR").unwrap());
    let compiler = cc::Build::new().cpp(true).get_compiler();
    let run = |args: &[&str], to: &PathBuf| {
        let ok = std::process::Command::new(compiler.path())
            .args(args)
            .arg("-o")
            .arg(to)
            .status()
            .is_ok_and(|s| s.success());
        assert!(
            ok,
            "{} did not build {}",
            compiler.path().display(),
            to.display()
        );
    };
    // Vulkan's headers alone, not the rest of /usr/include: they are the build system's (libvulkan-dev).
    let vulkan = out.join("vulkan-headers");
    let _ = std::fs::remove_dir_all(&vulkan);
    std::fs::create_dir_all(&vulkan).unwrap();
    let from = std::env::var("VULKAN_HEADERS").unwrap_or("/usr/include".into());
    println!("cargo:rerun-if-env-changed=VULKAN_HEADERS");
    for d in ["vulkan", "vk_video"] {
        std::fs::create_dir_all(vulkan.join(d)).unwrap();
        let files = std::fs::read_dir(PathBuf::from(&from).join(d))
            .unwrap_or_else(|e| panic!("{from}/{d}: {e}: install libvulkan-dev"));
        for f in files.flatten() {
            std::fs::copy(f.path(), vulkan.join(d).join(f.file_name())).unwrap();
        }
    }
    let include = format!("-I{}", vulkan.display());
    // Nothing beside it is needed: the compiler's own runtime is inside.
    run(
        &[
            "-Os",
            "-s",
            "-Wall",
            "-Wno-cast-function-type",
            "-fno-exceptions",
            "-fno-rtti",
            "-static",
            "-shared",
            &include,
            "src/win/game/hook.cpp",
            "-luuid",
            "-luser32",
        ],
        &out.join("luch-game.dll"),
    );
    println!("cargo:rustc-env=LUCH_SECTION={}", section_size());
}

/// sizeof(Shared), as section.h's SECTION says and hook.cpp's static_assert holds it to.
fn section_size() -> u32 {
    std::fs::read_to_string("src/win/game/section.h")
        .unwrap()
        .lines()
        .find_map(|l| l.strip_prefix("#define SECTION "))
        .and_then(|v| v.split_whitespace().next()?.parse().ok())
        .expect("SECTION in section.h")
}

/// The icon (assets/luch.ico, from assets/luch.svg) and the version block, compiled with windres (mingw-w64's, or
/// WINDRES) and linked into the program. Without windres the program builds without them.
fn resources() {
    println!("cargo:rerun-if-changed=assets/luch.ico");
    println!("cargo:rerun-if-env-changed=WINDRES");
    let dir = PathBuf::from(std::env::var("CARGO_MANIFEST_DIR").unwrap());
    let out = PathBuf::from(std::env::var("OUT_DIR").unwrap());
    let version = std::env::var("CARGO_PKG_VERSION").unwrap();
    let mut n: Vec<u32> = version
        .split(['.', '-'])
        .filter_map(|p| p.parse().ok())
        .collect();
    n.resize(4, 0);
    let numbers = format!("{},{},{},{}", n[0], n[1], n[2], n[3]);
    let icon = dir.join("assets").join("luch.ico");
    let rc = format!(
        r#"1 ICON "{icon}"
1 VERSIONINFO
FILEVERSION {numbers}
PRODUCTVERSION {numbers}
BEGIN
  BLOCK "StringFileInfo"
  BEGIN
    BLOCK "040904b0"
    BEGIN
      VALUE "CompanyName", "Luch"
      VALUE "FileDescription", "Luch"
      VALUE "FileVersion", "{version}"
      VALUE "InternalName", "luch-win"
      VALUE "LegalCopyright", "GPL-3.0-or-later"
      VALUE "OriginalFilename", "luch-win.exe"
      VALUE "ProductName", "Luch"
      VALUE "ProductVersion", "{version}"
    END
  END
  BLOCK "VarFileInfo"
  BEGIN
    VALUE "Translation", 0x409, 1200
  END
END
"#,
        icon = icon.display().to_string().replace('\\', "/"),
    );
    let rc_file = out.join("luch-win.rc");
    let obj = out.join("luch-win-res.o");
    std::fs::write(&rc_file, rc).unwrap();
    let windres = std::env::var("WINDRES").ok();
    let tools: Vec<&str> = match &windres {
        Some(w) => vec![w.as_str()],
        None => vec!["x86_64-w64-mingw32-windres", "windres"],
    };
    for tool in tools {
        let ok = std::process::Command::new(tool)
            .arg(&rc_file)
            .args(["-O", "coff", "-o"])
            .arg(&obj)
            .status()
            .is_ok_and(|s| s.success());
        if ok {
            println!("cargo:rustc-link-arg-bins={}", obj.display());
            return;
        }
    }
    println!("cargo:warning=no windres: luch-win.exe is built without its icon and version");
}
