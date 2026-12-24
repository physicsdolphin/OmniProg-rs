// SPDX-License-Identifier: GPL-3.0-or-later
//! Builds the platform helpers used by the Winio workbench and embeds the
//! Windows icon/version resource. Linux uses a small Qt 6 shim for the charcoal
//! palette and window integration; macOS compiles an AppKit helper for native
//! event/icon hooks. Windows (WinUI) carries its icon and version metadata in
//! the executable resource.

use std::env;
use std::fs;
use std::path::PathBuf;

const APP_ICON_RESOURCE_ID: u32 = 1;

fn version_quad(version: &str) -> [u16; 4] {
    let core = version.split(['-', '+']).next().unwrap_or(version);
    let mut parts = [0u16; 4];
    for (slot, token) in parts.iter_mut().zip(core.split('.')) {
        *slot = token.parse().unwrap_or(0);
    }
    parts
}

fn embed_windows_resources() {
    let manifest_dir = PathBuf::from(env::var("CARGO_MANIFEST_DIR").unwrap());
    let icon = manifest_dir.join("../../assets/omniprog.ico");
    println!("cargo:rerun-if-changed={}", icon.display());
    let icon = icon
        .canonicalize()
        .expect("application icon assets/omniprog.ico is missing");
    let out_dir = PathBuf::from(env::var("OUT_DIR").unwrap());
    let rc = out_dir.join("omniprog-workbench.rc");
    let version = env::var("CARGO_PKG_VERSION").unwrap();
    let [major, minor, patch, build] = version_quad(&version);
    let icon_path = icon.display().to_string().replace('\\', "\\\\");
    let rc_text = format!(
        r#"{APP_ICON_RESOURCE_ID} ICON "{icon_path}"
{APP_ICON_RESOURCE_ID} VERSIONINFO
FILEVERSION {major},{minor},{patch},{build}
PRODUCTVERSION {major},{minor},{patch},{build}
FILEFLAGSMASK 0x3FL
FILEFLAGS 0x0L
FILEOS 0x40004L
FILETYPE 0x1L
FILESUBTYPE 0x0L
BEGIN
  BLOCK "StringFileInfo"
  BEGIN
    BLOCK "040904B0"
    BEGIN
      VALUE "CompanyName", "OmniProg-rs contributors"
      VALUE "FileDescription", "OmniProg-rs Universal Programmer Workbench"
      VALUE "FileVersion", "{version}"
      VALUE "InternalName", "omniprog-workbench"
      VALUE "LegalCopyright", "GPL-3.0-or-later"
      VALUE "OriginalFilename", "omniprog-workbench.exe"
      VALUE "ProductName", "OmniProg-rs"
      VALUE "ProductVersion", "{version}"
    END
  END
  BLOCK "VarFileInfo"
  BEGIN
    VALUE "Translation", 0x409, 1200
  END
END
"#
    );
    fs::write(&rc, rc_text).expect("write generated Windows resource script");
    embed_resource::compile(&rc, embed_resource::NONE)
        .manifest_optional()
        .expect("compile Windows icon and version resource");
}

#[cfg(target_os = "linux")]
fn build_qt_shim() {
    let modules = vec!["Widgets".to_string(), "Gui".to_string(), "Core".to_string()];
    let qbuild = match qt_build_utils::QtBuild::new(modules) {
        Ok(q) => q,
        Err(e) => panic!("omniprog-workbench requires Qt 6 Widgets on Linux: {e}"),
    };

    let mut build = cc::Build::new();
    build
        .cpp(true)
        .std("c++17")
        .file("src/qt_shim.cpp")
        .includes(qbuild.include_paths());
    qbuild.cargo_link_libraries(&mut build);
    build.compile("omniprog_qt_shim");
}

#[cfg(not(target_os = "linux"))]
fn build_qt_shim() {}

fn main() {
    println!("cargo:rerun-if-changed=build.rs");
    println!("cargo:rerun-if-changed=src/qt_shim.cpp");
    println!("cargo:rerun-if-changed=src/appkit_shim.mm");

    let target_os = env::var("CARGO_CFG_TARGET_OS").unwrap_or_default();
    if target_os == "windows" {
        embed_windows_resources();
        return;
    }
    if target_os == "macos" {
        // Tiny AppKit helper: installs the Enter-to-find event monitor on the
        // native search NSTextField that Winio does not expose key events for.
        cc::Build::new()
            .cpp(true)
            .flag("-ObjC++")
            .file("src/appkit_shim.mm")
            .compile("omniprog_appkit_shim");
        println!("cargo:rustc-link-lib=framework=AppKit");
        return;
    }
    if target_os == "linux" {
        build_qt_shim();
    }
}
