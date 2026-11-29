#![allow(dead_code)]
// Ported code prioritizes behavioural parity with the TypeScript original;
// the remaining clippy findings below are style-only.
#![allow(
    clippy::needless_borrow,
    clippy::regex_creation_in_loops,
    clippy::manual_div_ceil,
    clippy::get_first,
    clippy::needless_range_loop,
    clippy::unnecessary_sort_by,
    clippy::manual_clamp,
    clippy::unnecessary_cast,
    clippy::type_complexity,
    clippy::unnecessary_to_owned,
    clippy::unnecessary_map_or,
    clippy::too_many_arguments,
    clippy::unnecessary_lazy_evaluations,
    clippy::explicit_auto_deref,
    clippy::double_ended_iterator_last,
    clippy::collapsible_match,
    clippy::bind_instead_of_map,
    clippy::useless_format,
    clippy::useless_conversion,
    clippy::unnecessary_min_or_max,
    clippy::question_mark,
    clippy::manual_split_once,
    clippy::manual_pattern_char_comparison,
    clippy::manual_ignore_case_cmp,
    clippy::manual_contains,
    clippy::manual_checked_ops,
    clippy::iter_cloned_collect,
    clippy::doc_overindented_list_items,
    clippy::bool_comparison
)]

mod api;
mod nbt;
mod png;
mod worldmap;
mod zip;
mod extmeta;
mod relations;
mod velocity;
mod bungee;
mod proxy_config;
mod proxy_setup;
mod network;
mod configs;
mod backups;
mod icons;
mod images;
mod server_icon;
mod avatars;
mod map_service;
mod map_export;
mod registry;
mod sources;
mod mod_sources;
mod mcmod;
mod downloader;
mod installers;
mod python;
mod mcdr;
mod topology;
mod backends;
mod forwarding;
mod network_join;
mod positions;
mod rcon;
mod player_details;
mod plugins;
mod files;
mod importer;
mod item_assets;
mod java;
mod layout;
mod model;
mod ping;
mod players;
mod portable;
mod properties;
mod proxy;
mod removal;
mod server_manager;
mod single_instance;
mod startscript;
mod store;
mod util;

use std::sync::{Arc, Mutex};
use std::time::{SystemTime, UNIX_EPOCH};

use serde_json::json;
use tauri::{Emitter, Manager, WindowEvent};

pub struct AppState {
    pub data_dir: portable::DataDirChoice,
    pub store: Arc<Mutex<store::Store>>,
    pub manager: Arc<server_manager::ServerManager>,
    pub started_at: u64,
}

fn epoch_ms() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_millis() as u64)
        .unwrap_or(0)
}

pub fn run() {
    let builder = tauri::Builder::default();

    let builder = builder
        .plugin(tauri_plugin_dialog::init())
        .setup(|app| {
            let data_dir = portable::resolve(app.handle());
            if !single_instance::acquire(&data_dir.dir.to_string_lossy()) {
                std::process::exit(0);
            }
            let store = Arc::new(Mutex::new(
                store::Store::load(&data_dir.dir)
                    .map_err(|err| -> Box<dyn std::error::Error> { err.into() })?,
            ));
            let manager = Arc::new(server_manager::ServerManager::new(
                store.clone(),
                app.handle().clone(),
            ));

            app.manage(AppState {
                data_dir,
                store,
                manager,
                started_at: epoch_ms(),
            });

            if let Some(window) = app.get_webview_window("main") {
                let handle = window.clone();
                window.on_window_event(move |event| {
                    if matches!(event, WindowEvent::Resized(_)) {
                        let maximized = handle.is_maximized().unwrap_or(false);
                        let _ = handle.emit("window:state", vec![json!(maximized)]);
                    }
                });
            }

            Ok(())
        })
        .invoke_handler(tauri::generate_handler![api::api_invoke]);

    let app = builder
        .build(tauri::generate_context!())
        .expect("启动 CraftDesk 失败");

    app.run(|app_handle, event| {
        if matches!(event, tauri::RunEvent::ExitRequested { .. }) {
            if let Some(state) = app_handle.try_state::<AppState>() {
                let manager = state.manager.clone();
                tauri::async_runtime::block_on(manager.dispose());
            }
        }
    });
}
