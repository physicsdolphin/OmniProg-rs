// SPDX-License-Identifier: GPL-3.0-or-later
//! Builds the tiny Qt theme shim used by the Linux (Qt 6) backend.
//!
//! Winio does not expose an application palette API, so the workbench applies
//! its charcoal palette to the native Qt widget style from a small C++ helper
//! that is only compiled for Linux targets. Windows (WinUI) and macOS (AppKit)
//! pick up their native appearance and skip this shim entirely.

fn main() {
    println!("cargo:rerun-if-changed=build.rs");
    println!("cargo:rerun-if-changed=src/qt_shim.cpp");
    println!("cargo:rerun-if-changed=src/appkit_shim.mm");

    let target_os = std::env::var("CARGO_CFG_TARGET_OS").unwrap_or_default();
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
    if target_os != "linux" {
        return;
    }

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
