mod account_probe;
mod agent;
mod ai_quota;
mod app_paths;
mod asset_commands;
mod assets_db;
mod automation;
mod browser;
mod browser_probe;
mod cdp;
mod cloudflare;
mod colab_probe;
mod commands;
mod cookie_session;
mod database;
mod domain_probe;
mod fx;
mod google_auto_login;
mod google_protocol;
mod home_account_summary;
mod membership_probe;
mod profile_occupancy;
mod security_rotate_password;
mod security_rotate_totp;
mod single_instance;
mod sms;
mod ssh_client;
mod totp;
mod tray;

pub use database::{init_database, Database};

use std::sync::Mutex;
use tauri::Manager;

/// 启动桌面应用（自用版：无 HTTP 服务、无登录、无加密）
pub fn run() {
    let data_dir = app_paths::data_dir();
    let mut single_instance_guard = match single_instance::acquire(&data_dir) {
        single_instance::SingleInstanceOutcome::Primary(guard) => guard,
        single_instance::SingleInstanceOutcome::ExistingNotified => return,
    };

    let conn = init_database().expect("Failed to initialize database");
    if let Err(e) = database::create_backup(&conn, Some("startup")) {
        log::warn!("启动自动备份失败: {}", e);
    }
    match database::profiles_owner_id(&conn) {
        Ok(id) => browser::set_owner_id(id),
        Err(e) => log::warn!("读取浏览器配置归属标识失败: {}", e),
    }
    let db = Database(Mutex::new(conn));

    let app = tauri::Builder::default()
        .plugin(tauri_plugin_dialog::init())
        // 在线更新：从 GitHub Releases 的 latest.json 检查新版本，安装包须带签名（公钥在 tauri.conf.json）
        .plugin(tauri_plugin_updater::Builder::new().build())
        .plugin(tauri_plugin_process::init())
        .manage(db)
        .manage(sms::SmsService::new())
        .manage(ai_quota::AiOAuthManager::new())
        .manage(account_probe::AccountProbeInFlight::new())
        .manage(browser_probe::BrowserProbeCoordinator::new())
        .manage(automation::BrowserAutomationManager::new())
        .manage(ssh_client::SshSessionManager::new())
        .manage(agent::AgentStreamManager::new())
        .manage(tray::AppCloseState::new())
        .setup(move |app| {
            if cfg!(debug_assertions) {
                app.handle().plugin(
                    tauri_plugin_log::Builder::default()
                        .level(log::LevelFilter::Info)
                        .build(),
                )?;
            }
            if let Err(err) = tray::setup_tray(app.handle()) {
                log::warn!("初始化系统托盘失败: {}", err);
            }
            let wake_handle = app.handle().clone();
            single_instance_guard.start_listening_with_confirm(move || {
                let is_exiting = || {
                    wake_handle
                        .try_state::<tray::AppCloseState>()
                        .is_some_and(|s| s.is_exit_allowed())
                };
                if is_exiting() {
                    return false;
                }
                let (tx, rx) = std::sync::mpsc::sync_channel::<bool>(1);
                let handle = wake_handle.clone();
                if wake_handle
                    .run_on_main_thread(move || {
                        let mut alive = !handle
                            .try_state::<tray::AppCloseState>()
                            .is_some_and(|s| s.is_exit_allowed())
                            && handle.get_webview_window("main").is_some();
                        if alive {
                            tray::show_main_window(&handle);
                            alive = !handle
                                .try_state::<tray::AppCloseState>()
                                .is_some_and(|s| s.is_exit_allowed());
                        }
                        let _ = tx.send(alive);
                    })
                    .is_err()
                {
                    return false;
                }
                let deadline = std::time::Instant::now() + std::time::Duration::from_millis(800);
                loop {
                    if is_exiting() {
                        return false;
                    }
                    let remaining = deadline.saturating_duration_since(std::time::Instant::now());
                    if remaining.is_zero() {
                        return false;
                    }
                    match rx.recv_timeout(remaining.min(std::time::Duration::from_millis(15))) {
                        Ok(alive) => return alive,
                        Err(std::sync::mpsc::RecvTimeoutError::Timeout) => continue,
                        Err(std::sync::mpsc::RecvTimeoutError::Disconnected) => return false,
                    }
                }
            });
            app.manage(single_instance::SingleInstanceState::new(
                single_instance_guard,
            ));
            Ok(())
        })
        .on_window_event(|window, event| {
            if let tauri::WindowEvent::CloseRequested { api, .. } = event {
                tray::handle_window_close_requested(window, api);
            }
        })
        .invoke_handler(tauri::generate_handler![
            commands::get_home_account_summary,
            commands::get_accounts,
            commands::create_account,
            commands::update_account,
            commands::delete_account,
            commands::delete_all_accounts,
            commands::get_deleted_accounts,
            commands::restore_account,
            commands::purge_account,
            commands::purge_all_deleted,
            commands::create_backup,
            commands::list_backups,
            commands::restore_backup,
            commands::toggle_status,
            commands::get_account_history,
            commands::get_account_by_id,
            commands::generate_totp,
            commands::batch_import,
            commands::export_accounts_text,
            commands::export_accounts_to_file,
            commands::fetch_sms_code,
            commands::open_account_browser,
            commands::open_account_browser_url,
            commands::get_browser_statuses,
            commands::clear_browser_cache,
            commands::delete_browser_profiles,
            commands::get_browser_settings,
            commands::save_browser_settings,
            commands::get_browser_usage,
            commands::open_browser_profile_dir,
            commands::reset_browser_profiles,
            commands::clean_orphan_browser_profiles,
            commands::reset_browser_settings,
            asset_commands::get_workspace_overview,
            asset_commands::get_usd_cny_rate,
            asset_commands::get_renewals_summary,
            asset_commands::advance_renewal,
            asset_commands::get_reminders,
            asset_commands::create_reminder,
            asset_commands::update_reminder,
            asset_commands::delete_reminder,
            asset_commands::complete_reminder,
            asset_commands::write_text_file,
            asset_commands::read_text_file,
            asset_commands::open_external_url,
            asset_commands::get_payment_cards,
            asset_commands::create_payment_card,
            asset_commands::update_payment_card,
            asset_commands::delete_payment_card,
            asset_commands::get_domains,
            asset_commands::create_domain,
            asset_commands::update_domain,
            asset_commands::delete_domain,
            asset_commands::probe_domain,
            asset_commands::get_cloudflare_connections,
            asset_commands::save_cloudflare_connection,
            asset_commands::delete_cloudflare_connection,
            asset_commands::list_cloudflare_zones,
            asset_commands::import_cloudflare_zones,
            asset_commands::list_domain_dns_records,
            asset_commands::apply_domain_dns_record,
            asset_commands::get_ai_subscriptions,
            asset_commands::create_ai_subscription,
            asset_commands::update_ai_subscription,
            asset_commands::delete_ai_subscription,
            asset_commands::get_gemini_oauth_config,
            asset_commands::save_gemini_oauth_config,
            asset_commands::start_ai_oauth,
            asset_commands::get_ai_oauth_status,
            asset_commands::complete_ai_oauth,
            asset_commands::cancel_ai_oauth,
            asset_commands::disconnect_ai_oauth,
            asset_commands::refresh_ai_subscription_quota,
            asset_commands::read_antigravity_cli_quota,
            asset_commands::get_servers,
            asset_commands::create_server,
            asset_commands::update_server,
            asset_commands::delete_server,
            asset_commands::probe_server,
            asset_commands::reset_server_host_fingerprint,
            asset_commands::get_app_monitor_settings,
            asset_commands::save_app_monitor_settings,
            asset_commands::ssh_open_session,
            asset_commands::ssh_write_session,
            asset_commands::ssh_resize_session,
            asset_commands::ssh_close_session,
            asset_commands::ssh_list_sessions,
            asset_commands::sftp_list_dir,
            asset_commands::sftp_download_file,
            asset_commands::sftp_upload_file,
            asset_commands::sftp_mkdir,
            asset_commands::sftp_remove,
            asset_commands::get_agent_settings,
            asset_commands::save_agent_settings,
            asset_commands::test_agent_connection,
            asset_commands::fetch_agent_models,
            asset_commands::get_agent_context_status,
            asset_commands::compact_agent_context,
            asset_commands::get_agent_memory,
            asset_commands::add_agent_memory_entry,
            asset_commands::update_agent_memory_entry,
            asset_commands::delete_agent_memory_entry,
            asset_commands::clear_agent_memory,
            asset_commands::open_agent_memory_dir,
            asset_commands::get_agent_messages,
            asset_commands::clear_agent_messages,
            asset_commands::send_agent_message,
            asset_commands::cancel_agent_stream,
            asset_commands::apply_agent_proposal,
            asset_commands::reject_agent_proposal,
            asset_commands::get_window_close_settings,
            asset_commands::save_window_close_settings,
            asset_commands::handle_window_close,
            asset_commands::get_account_categories,
            asset_commands::create_account_category,
            asset_commands::update_account_category,
            asset_commands::delete_account_category,
            asset_commands::get_account_probes,
            asset_commands::get_account_probe_settings,
            asset_commands::save_account_probe_settings,
            asset_commands::get_colab_oauth_config,
            asset_commands::save_colab_oauth_config,
            asset_commands::start_account_oauth,
            asset_commands::get_account_oauth_status,
            asset_commands::complete_account_oauth,
            asset_commands::cancel_account_oauth,
            asset_commands::disconnect_account_oauth,
            asset_commands::probe_account,
            asset_commands::apply_detected_account_status,
            asset_commands::set_account_manual_status_lock,
            asset_commands::get_automation_settings,
            asset_commands::save_automation_settings,
            asset_commands::start_automation_job,
            asset_commands::get_automation_job_state,
            asset_commands::pause_automation_job,
            asset_commands::resume_automation_job,
            asset_commands::stop_automation_job,
            asset_commands::focus_automation_window,
            asset_commands::scan_resume_automation_item,
            asset_commands::skip_automation_item,
            // Google 协议直连与 Cookie 会话仓
            asset_commands::get_protocol_settings,
            asset_commands::save_protocol_settings,
            asset_commands::test_protocol_proxy,
            asset_commands::get_account_cookie_summary,
            asset_commands::import_account_cookies,
            asset_commands::sync_firefox_profile_cookies,
            asset_commands::verify_account_cookie_session,
            asset_commands::clear_account_cookies,
            asset_commands::submit_antigravity_appeal,
            asset_commands::probe_account_flow,
        ])
        .build(tauri::generate_context!())
        .expect("error while building tauri application");

    app.run(|app_handle, event| {
        if matches!(
            event,
            tauri::RunEvent::Exit | tauri::RunEvent::ExitRequested { .. }
        ) {
            if let Some(close_state) = app_handle.try_state::<tray::AppCloseState>() {
                close_state.allow_exit();
            }
            if let Some(si) = app_handle.try_state::<single_instance::SingleInstanceState>() {
                si.release();
            }
            if let Some(mgr) = app_handle.try_state::<automation::BrowserAutomationManager>() {
                mgr.stop_all_sync();
            }
            if let Some(coord) = app_handle.try_state::<browser_probe::BrowserProbeCoordinator>() {
                coord.kill_all_active();
            }
        }
        #[cfg(target_os = "macos")]
        if let tauri::RunEvent::Reopen { .. } = event {
            tray::show_main_window(app_handle);
        }
        #[cfg(not(target_os = "macos"))]
        let _ = (app_handle, event);
    });
}
