mod accounts;
mod api;
mod changelog;
mod config;
mod forksync;
mod hashing;
mod launch;
mod launch_opts;
mod loose;
mod manage;
mod move_mods;
mod packs;
mod publish;
mod server;
mod sso;
mod steam;
mod subscribe;
#[cfg(test)]
mod testutil;
mod updater;
mod usage;
mod vdf;
mod vfs;

use tauri::{Emitter, Manager};

#[cfg_attr(mobile, tauri::mobile_entry_point)]
pub fn run() {
    let context = tauri::generate_context!();
    let args: Vec<String> = std::env::args().collect();
    if let Some(request) = launch::parse_args(&args) {
        launch::run(request, context);
    }
    tauri::Builder::default()
        // A second instance would sweep the first one's staging folders, so it focuses the first and exits
        .plugin(tauri_plugin_single_instance::init(|app, _args, _cwd| {
            if let Some(window) = app.get_webview_window("main") {
                let _ = window.unminimize();
                let _ = window.set_focus();
            }
        }))
        .plugin(tauri_plugin_opener::init())
        .plugin(tauri_plugin_clipboard_manager::init())
        .plugin(tauri_plugin_updater::Builder::new().build())
        .manage(launch::Pending::default())
        .setup(|app| {
            accounts::init(app.handle());
            launch::serve(app.handle().clone());
            // A launch window updating a pack owns its staging folders, so this start leaves them alone
            let launch_busy = launch::launch_window_open();
            // Runs before the window loads, so before the first scan and before any op can stage
            // Listed now, removed off the main thread so a large leftover does not delay the window
            if let Some(mods_dir) = vfs::get_mods_dir(app.handle()).ok().filter(|_| !launch_busy) {
                if let Ok(dir) = config::app_dir(app.handle()) {
                    move_mods::recover(&dir.join(move_mods::MARKER), &mods_dir, vfs::get_paks_dir(app.handle()).ok().as_deref());
                }
                let rolled_back = loose::recover(&mods_dir);
                if rolled_back > 0 {
                    eprintln!("[LOOSE] Rolled back {} game files of an enable that did not finish", rolled_back);
                }
                if let Ok(paks_dir) = vfs::get_paks_dir(app.handle()) {
                    loose::turn_off_changed(&mods_dir, &paks_dir);
                }
                let handle = app.handle().clone();
                std::thread::spawn(move || steam::fix_moved_manager(&handle));
                let leftovers = vfs::leftover_staging(&mods_dir);
                if !leftovers.is_empty() {
                    std::thread::spawn(move || vfs::remove_staging(&leftovers));
                }
            }
            Ok(())
        })
        .on_window_event(|window, event| {
            if let tauri::WindowEvent::CloseRequested { api, .. } = event {
                let app = window.app_handle();
                let Ok(mods_dir) = vfs::get_mods_dir(app) else { return };
                if let Some(blocked) = publish::close_blocked(&mods_dir) {
                    api.prevent_close();
                    let _ = window.emit("close-blocked", blocked);
                }
            }
        })
        .invoke_handler(tauri::generate_handler![
            sso::authenticate_nexus,
            config::load_config,
            config::save_config,
            config::pick_game_folder,
            config::pick_storage_folder,
            config::get_default_storage_path,
            config::auto_detect_game_path,
            config::get_api_key,
            accounts::list_servers,
            accounts::sign_in_server,
            accounts::cancel_sign_in,
            accounts::sign_out_server,
            manage::pack_invite_link,
            manage::reset_pack_invite,
            manage::pack_viewers,
            manage::remove_pack_viewer,
            manage::pack_editor_invite_link,
            manage::pack_editors,
            manage::remove_pack_editor,
            manage::clear_publish_hold,
            manage::pack_access,
            manage::leave_pack,
            manage::delete_server_pack,
            manage::uploader_invite_link,
            manage::server_users,
            manage::remove_server_user,
            publish::publish_pack_cmd,
            publish::list_dirty_packs,
            publish::close_blocked_now,
            publish::force_close,
            subscribe::inspect_pack_link,
            subscribe::add_pack_from_link,
            subscribe::check_pack_updates,
            subscribe::pack_changelog,
            subscribe::update_linked_pack,
            subscribe::verify_linked_pack,
            subscribe::redownload_mods,
            subscribe::cancel_pack_op,
            subscribe::preview_switch,
            subscribe::switch_pack,
            config::save_preset,
            config::delete_preset,
            config::load_presets,
            api::fetch_mod_metadata,
            api::open_browser_url,
            api::open_game_path,
            forksync::fork_sync_preview,
            forksync::sync_fork,
            forksync::fork_sync_status,
            forksync::fork_origin,
            forksync::link_fork_source,
            forksync::unlink_fork_source,
            launch::launch_game,
            launch::launch_reply,
            launch::launch_check,
            launch::launch_update,
            launch::launch_set_choice,
            launch::is_launch_mode,
            api::fetch_trending_mods,
            api::fetch_latest_mods,
            api::search_nexus_mods,
            vfs::scan_local_mods,
            vfs::mods_link_kind,
            vfs::relink_mods,
            vfs::open_developer_settings,
            move_mods::move_mods_folder,
            move_mods::cancel_mods_move,
            move_mods::suggest_mods_base,
            move_mods::answer_mods_base,
            vfs::refresh_installed_mod_updates,
            vfs::install_mod_archive,
            vfs::set_mod_file,
            vfs::fill_unknown_mod_files,
            vfs::set_addon_file,
            loose::deploy_setup,
            loose::set_deploy_rules,
            loose::deploy_clashes,
            loose::program_files_to_allow,
            loose::allow_program_files,
            loose::pick_game_subfolder,
            loose::game_file_backups,
            loose::restore_all_game_files,
            steam::steam_launch_status,
            steam::set_launch_check,
            steam::close_steam,
            steam::start_steam,
            api::list_mod_files,
            vfs::toggle_mod,
            vfs::pick_mod_archive,
            vfs::delete_mod,
            vfs::move_to_pack,
            vfs::remove_from_pack,
            vfs::apply_preset,
            vfs::load_packs,
            vfs::delete_pack,
            vfs::fork_pack,
            vfs::create_pack,
            vfs::get_pack_size,
            vfs::pick_export_path,
            vfs::export_preset,
            vfs::pick_preset_archive,
            vfs::inspect_preset_archive,
            vfs::import_preset,
            vfs::toggle_all_mods,
            vfs::install_addon,
            vfs::toggle_addon,
            vfs::remove_addon,
            updater::check_for_app_update,
            updater::install_app_update,
            usage::report_pack_use_on_open,
            usage::set_report_pack_use,
            usage::pack_use_blocked
        ])
        .run(context)
        .expect("error while running tauri application");
}
