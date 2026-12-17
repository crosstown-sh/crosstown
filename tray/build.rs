use std::{env, fs, path::PathBuf, process::Command};

// Both resource formats accept the same PNGs. Keep the art and pixels
// from the release icon, only replacing the directory of image offsets.
fn icon() -> Vec<u8> {
    let data = fs::read("../assets/Crosstown.icns").expect("Crosstown icon");
    assert_eq!(&data[..4], b"icns");
    let mut at = 8;
    let mut images = Vec::new();
    while at < data.len() {
        let size = u32::from_be_bytes(data[at + 4..at + 8].try_into().unwrap()) as usize;
        let image = &data[at + 8..at + size];
        if image.starts_with(b"\x89PNG\r\n\x1a\n") {
            let edge = u32::from_be_bytes(image[16..20].try_into().unwrap());
            if edge <= 256 && image[16..20] == image[20..24] {
                images.push((edge, image));
            }
        }
        at += size;
    }
    assert!(images.iter().any(|(n, _)| *n == 256));
    images.sort_by_key(|v| v.0);
    let mut ico = vec![0, 0, 1, 0];
    ico.extend((images.len() as u16).to_le_bytes());
    let mut offset = (6 + 16 * images.len()) as u32;
    for &(n, image) in &images {
        ico.extend([n as u8, n as u8, 0, 0, 1, 0, 32, 0]);
        ico.extend((image.len() as u32).to_le_bytes());
        ico.extend(offset.to_le_bytes());
        offset += image.len() as u32;
    }
    for (_, image) in images {
        ico.extend(image);
    }
    ico
}

fn main() {
    println!("cargo:rerun-if-changed=windows");
    println!("cargo:rerun-if-changed=../assets/Crosstown.icns");
    if env::var("CARGO_CFG_TARGET_OS").as_deref() != Ok("windows") {
        return;
    }
    let dir = PathBuf::from(env::var_os("OUT_DIR").unwrap());
    let v = env!("CARGO_PKG_VERSION");
    let parts = format!(
        "{}.{}.{}.0",
        env!("CARGO_PKG_VERSION_MAJOR"),
        env!("CARGO_PKG_VERSION_MINOR"),
        env!("CARGO_PKG_VERSION_PATCH")
    );
    fs::write(dir.join("Crosstown.ico"), icon()).unwrap();
    fs::write(
        dir.join("app.rc"),
        include_str!("windows/app.rc").replace("@VERSION@", v).replace("@NUMBERS@", &parts.replace('.', ",")),
    )
    .unwrap();
    fs::write(dir.join("app.manifest"), include_str!("windows/app.manifest").replace("@VERSION@", &parts)).unwrap();
    let msvc = env::var("CARGO_CFG_TARGET_ENV").as_deref() == Ok("msvc");
    let native = cfg!(windows) && msvc;
    let rc = if native { "rc.exe" } else { "llvm-rc" };
    let mut build = Command::new(rc);
    if !native {
        build.arg("/no-preprocess");
    }
    assert!(
        build
            .current_dir(&dir)
            .args(["/FO", "app.res", "app.rc"])
            .status()
            .expect("Windows SDK rc.exe or LLVM llvm-rc on PATH")
            .success(),
        "could not compile Windows resources"
    );
    let resource = if msvc {
        // The resource already provides a complete application manifest.
        println!("cargo:rustc-link-arg-bin=xt-tray=/MANIFEST:NO");
        "app.res"
    } else {
        let arch = match env::var("CARGO_CFG_TARGET_ARCH").unwrap().as_str() {
            "x86_64" => "X64",
            "aarch64" => "ARM64",
            "x86" => "X86",
            _ => panic!("unsupported Windows architecture"),
        };
        assert!(
            Command::new("llvm-cvtres")
                .current_dir(&dir)
                .arg(format!("/MACHINE:{arch}"))
                .args(["/TIMESTAMP:0", "/OUT:app.obj", "app.res"])
                .status()
                .expect("llvm-cvtres on PATH")
                .success(),
            "could not convert Windows resources"
        );
        "app.obj"
    };
    println!("cargo:rustc-link-arg-bin=xt-tray={}", dir.join(resource).display());
}
