// SPDX-License-Identifier: GPL-3.0-or-later
#![cfg_attr(not(debug_assertions), windows_subsystem = "windows")]

//! OmniProg workbench prototype: native Winio/Qt shell around a custom
//! charcoal-painted workbench with a real virtualized HEX editor.
//!
//! Run with `--help` for the flags (`--size`, `--lang`, `--empty`,
//! `--offline`, `--device`, `--single`, `--no-hotplug`). The workbench drives
//! the real `omniprog-engine`; simulator profiles are explicit choices and are
//! always labelled in the UI.

mod app;
mod engine_sync;
mod hex;
mod i18n;
mod layout;
mod menu;
mod messages;
mod model;
#[cfg(test)]
mod model_tests;
mod paint;
mod platform;
mod shortcuts;
mod theme;

use winio::prelude::*;

use omniprog_engine::MockProfile;

use crate::app::MainModel;
use crate::i18n::Lang;
use crate::model::{Config, DeviceChoice};

fn parse_size(s: &str) -> Option<(f64, f64)> {
    let lower = s.to_ascii_lowercase();
    let (w, h) = lower
        .split_once('x')
        .or_else(|| lower.split_once(','))
        .or_else(|| lower.split_once('*'))?;
    let w: f64 = w.trim().parse().ok()?;
    let h: f64 = h.trim().parse().ok()?;
    if (320.0..=7680.0).contains(&w) && (320.0..=4320.0).contains(&h) {
        Some((w, h))
    } else {
        None
    }
}

fn parse_args() -> std::result::Result<Config, String> {
    let mut cfg = Config::default();
    let mut args = std::env::args().skip(1);
    while let Some(arg) = args.next() {
        let (name, inline) = match arg.split_once('=') {
            Some((n, v)) => (n.to_string(), Some(v.to_string())),
            None => (arg.clone(), None),
        };
        let mut value = |what: &str| -> std::result::Result<String, String> {
            if let Some(v) = inline.clone() {
                Ok(v)
            } else {
                args.next()
                    .ok_or_else(|| format!("missing value for {what}"))
            }
        };
        match name.as_str() {
            "--help" | "-h" => {
                println!(
                    "omniprog-workbench — Winio workbench over omniprog-engine\n\
                     \n\
                     Options:\n  \
                       --size WxH       client window size (default 1440x900, minimum 1024x680)\n  \
                       --lang zh|en     UI language (default zh)\n  \
                       --device TARGET  explicit connection target:\n  \
                                        mock-xtw5f|0|xtw5f        simulated XTW-5F\n  \
                                        mock-ch341a|1|ch341a|rw simulated CH341A 3.3V (writable)\n  \
                                        mock                    generic simulator\n  \
                                        real-xtw5|xtw5          physical XTW-5 (never falls back to mock)\n  \
                                        real-ch341a             physical CH341A (never falls back to mock)\n  \
                                        real|hw                 first physical programmer found\n  \
                                        (default: simulator selected, disconnected until Connect)\n  \
                       --empty          start with empty write/read buffers\n  \
                       --offline        start disconnected\n  \
                       --single         force single-buffer HEX view\n  \
                       --no-hotplug     disable USB hotplug polling\n  \
                       -h, --help       show this help"
                );
                std::process::exit(0);
            }
            "--size" => {
                let v = value("--size")?;
                let (w, h) = parse_size(&v)
                    .ok_or_else(|| format!("invalid --size '{v}' (expected e.g. 1440x900)"))?;
                cfg.width = w;
                cfg.height = h;
            }
            "--lang" => {
                let v = value("--lang")?;
                cfg.lang = match v.to_ascii_lowercase().as_str() {
                    "zh" | "cn" | "zh-cn" | "chinese" => Lang::Zh,
                    "en" | "english" => Lang::En,
                    other => return Err(format!("invalid --lang '{other}' (expected zh or en)")),
                };
            }
            "--device" => {
                let v = value("--device")?;
                cfg.device = Some(match v.to_ascii_lowercase().as_str() {
                    "0" | "xtw5f" | "xtw-5f" | "mock-xtw5f" => {
                        DeviceChoice::Mock(MockProfile::Xtw5f)
                    }
                    "1" | "ch341a" | "ch341" | "rw" | "mock-ch341a" => {
                        DeviceChoice::Mock(MockProfile::Ch341a)
                    }
                    "mock" => DeviceChoice::Mock(MockProfile::Generic),
                    "xtw5" | "xtw-5" | "real-xtw5" => DeviceChoice::RealXtw5,
                    "real-ch341a" | "ch341a-real" => DeviceChoice::RealCh341a,
                    "real" | "hw" | "any" => DeviceChoice::RealAny,
                    other => {
                        return Err(format!(
                            "invalid --device '{other}' (expected 0/1/mock-xtw5f/mock-ch341a/real-xtw5/real-ch341a/real)"
                        ));
                    }
                });
            }
            "--empty" => cfg.empty = true,
            "--offline" => cfg.offline = true,
            "--single" => cfg.force_single = true,
            "--no-hotplug" => cfg.hotplug = false,
            other => return Err(format!("unknown argument '{other}' (try --help)")),
        }
    }
    Ok(cfg)
}

fn main() -> winio::Result<()> {
    let cfg = match parse_args() {
        Ok(c) => c,
        Err(e) => {
            eprintln!("error: {e}");
            std::process::exit(2);
        }
    };
    let app = App::builder().name("omniprog-workbench").build()?;
    app.block_on(MainModel::run_until_event(cfg))
}
