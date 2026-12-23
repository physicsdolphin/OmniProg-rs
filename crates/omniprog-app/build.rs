// SPDX-License-Identifier: GPL-3.0-or-later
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

fn main() {
    windows_reactor_setup::as_self_contained();
    if env::var("CARGO_CFG_TARGET_OS").as_deref() != Ok("windows") {
        return;
    }

    let manifest_dir = PathBuf::from(env::var("CARGO_MANIFEST_DIR").unwrap());
    let icon = manifest_dir.join("../../assets/omniprog.ico");
    println!("cargo:rerun-if-changed={}", icon.display());
    let icon = icon
        .canonicalize()
        .expect("application icon assets/omniprog.ico is missing");
    let out_dir = PathBuf::from(env::var("OUT_DIR").unwrap());
    let rc = out_dir.join("omniprog.rc");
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
      VALUE "FileDescription", "OmniProg-rs Universal Programmer"
      VALUE "FileVersion", "{version}"
      VALUE "InternalName", "omniprog-app"
      VALUE "LegalCopyright", "GPL-3.0-or-later"
      VALUE "OriginalFilename", "omniprog-app.exe"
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
