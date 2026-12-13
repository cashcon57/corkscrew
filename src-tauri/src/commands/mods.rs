//! Mod management commands: CRUD, archive management, notes, tags, and categories.

use crate::database;
use crate::bottles;
use crate::config;
use crate::downgrader;
use crate::games;
use crate::launcher;
use crate::plugins;
use crate::skse;
use crate::bottle_config;
use crate::bottles::{Bottle};
use crate::config::{AppConfig};
use crate::database::{InstalledMod};
use crate::deploy_journal;
use crate::deployer;
use crate::display_fix;
use crate::downgrader::{DowngradeStatus};
use crate::executables;
use crate::game_registry;
use crate::games::{DetectedGame};
use crate::installer;
use crate::launcher::{LaunchResult};
use crate::mod_types;
use crate::mod_updates;
use crate::nexus;
use crate::nxm_handler;
use crate::oauth;
use crate::plugins::skyrim_plugins::{PluginEntry};
use crate::progress;
use crate::rollback;
use crate::skse::{SkseStatus};
use crate::staging;
use crate::{AppState, check_game_lock, nexus_client, resolve_bottle, resolve_game};
use serde::{Serialize};
use std::path::{Path, PathBuf};
use std::time::Instant;
use tauri::Emitter;
use tauri::{AppHandle, State};

// --- Tauri Commands ---

/// Resolve the **effective** deploy directory for a mod by consulting the
/// per-game routing layers used by [`install_mod_cmd`]. Centralised so the
/// NXM auto-install path can apply the same routing instead of dumping
/// everything into `data_dir`.
///
/// Routing order:
/// 1. Per-plugin Vortex mod-type detection (`detect_mod_type_from_files` +
///    `vortex_mod_types`).
/// 2. Archive-shape `mod_types` registry, used when the plugin opts out of
///    legacy behaviour (`use_legacy_data_dir() == false`) or no plugin is
///    registered.
/// 3. Fallback to `data_dir`.
pub(crate) fn resolve_effective_deploy_dir(
    game_id: &str,
    game: &DetectedGame,
    data_dir: &Path,
    mod_name: &str,
    staged_files: &[String],
) -> (PathBuf, Option<String>) {
    let detected_mod_type = games::with_plugin(game_id, |plugin| {
        plugin.detect_mod_type_from_files(staged_files)
    })
    .flatten();

    let use_legacy = games::with_plugin(game_id, |p| p.use_legacy_data_dir())
        .unwrap_or(false);

    if let Some(ref mod_type_id) = detected_mod_type {
        let target = games::with_plugin(game_id, |plugin| {
            plugin
                .vortex_mod_types()
                .into_iter()
                .find(|t| t.id == *mod_type_id)
                .map(|t| t.target_path)
        })
        .flatten();
        if let Some(rel_path) = target {
            return (game.game_path.join(rel_path), detected_mod_type);
        }
        return (data_dir.to_path_buf(), detected_mod_type);
    }

    if !use_legacy {
        let target = mod_types::resolve_install_target(&game.game_path, mod_name, staged_files);
        return (target.target_dir, Some(target.type_id.to_string()));
    }

    (data_dir.to_path_buf(), None)
}

/// Returns true if `path` points at an existing regular file. Used by the
/// Reinstall flow to decide whether a mod's cached download archive is still
/// present before offering to reinstall from it (otherwise it falls back to a
/// file picker).
#[tauri::command]
pub fn file_exists(path: String) -> bool {
    std::path::Path::new(&path).is_file()
}

#[tauri::command]
pub async fn get_bottles() -> Result<Vec<Bottle>, String> {
    tokio::task::spawn_blocking(move || Ok(bottles::detect_bottles()))
        .await
        .map_err(crate::format_join_error)?
}

#[tauri::command]
pub async fn get_games(bottle_name: Option<String>) -> Result<Vec<DetectedGame>, String> {
    tokio::task::spawn_blocking(move || match bottle_name {
        Some(name) => {
            let bottle = resolve_bottle(&name)?;
            Ok(games::detect_games(&bottle))
        }
        None => Ok(games::detect_all_games()),
    })
    .await
    .map_err(crate::format_join_error)?
}

#[tauri::command]
pub async fn get_all_games(state: State<'_, AppState>) -> Result<Vec<DetectedGame>, String> {
    let db = state.db.clone();
    tokio::task::spawn_blocking(move || Ok(games::detect_all_games_with_custom(&db)))
        .await
        .map_err(crate::format_join_error)?
}

#[tauri::command]
pub fn list_supported_games() -> Result<Vec<game_registry::SupportedGame>, String> {
    Ok(game_registry::list_supported_games())
}

/// Categorisation of how well-supported a given game is.
///
/// The frontend uses this to badge games and gate first-install warnings for
/// experimental / unknown targets. Strings are stable identifiers consumed by
/// the TS-side `GameSupportTier` type.
#[derive(Debug, Clone, serde::Serialize, serde::Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum GameSupportTier {
    /// Has a dedicated Rust plugin AND has been end-to-end tested.
    Verified,
    /// Has a dedicated Rust plugin but the game itself is unverified
    /// (e.g. pre-release titles, mods not yet validated).
    Experimental,
    /// Supported via a Vortex extension fetched at runtime from
    /// `Nexus-Mods/vortex-games`.
    VortexExtension,
    /// Listed in the bundled Vortex registry JSON but no dedicated plugin
    /// nor an upstream extension matched.
    VortexRegistry,
    /// Discovered via Steam appmanifest scan or a custom user entry.
    /// Modding behaviour is untested for this game.
    Unknown,
}

/// Game IDs that have a dedicated, end-to-end-tested Rust plugin.
const VERIFIED_PLUGIN_IDS: &[&str] = &["skyrimse", "fallout4", "hogwartslegacy"];

/// Game IDs whose dedicated Rust plugin is known to be experimental.
/// We hard-code these rather than thread a `verified()` accessor through the
/// `GamePlugin` trait — the set is small and stable.
const EXPERIMENTAL_PLUGIN_IDS: &[&str] = &["hades2", "crimsondesert", "genshin"];

#[tauri::command]
pub fn get_game_support_tier(
    game_id: String,
    state: State<'_, AppState>,
) -> Result<GameSupportTier, String> {
    let id = game_id.as_str();

    // 1. Verified — explicit allow-list of dedicated, tested plugins.
    if VERIFIED_PLUGIN_IDS.contains(&id) {
        return Ok(GameSupportTier::Verified);
    }

    // 2. Thunderstore plugin? Use its `verified` flag from the spec table.
    if let Some(spec) = crate::plugins::thunderstore_games::SPECS
        .iter()
        .find(|s| s.game_id == id)
    {
        return Ok(if spec.verified {
            GameSupportTier::Verified
        } else {
            GameSupportTier::Experimental
        });
    }

    // 3. Other dedicated plugin marked experimental.
    if EXPERIMENTAL_PLUGIN_IDS.contains(&id) {
        return Ok(GameSupportTier::Experimental);
    }

    // 4. Vortex extension — only if a cached registration is present in DB.
    //    (The plugin registry can also contain RegistryGamePlugin entries
    //    sourced from `vortex_game_registry.json`; those are checked separately
    //    below so we don't conflate the two paths.)
    if crate::vortex_registry::load_cached(&state.db, id).is_some() {
        return Ok(GameSupportTier::VortexExtension);
    }

    // 5. Bundled Vortex registry JSON entry.
    if game_registry::get_game_entry(id).is_some() {
        return Ok(GameSupportTier::VortexRegistry);
    }

    // 6. Default — custom games and Steam-appmanifest-only discoveries.
    Ok(GameSupportTier::Unknown)
}

#[tauri::command]
pub async fn get_game_version(
    game_id: String,
    bottle_name: String,
) -> Result<Option<String>, String> {
    tokio::task::spawn_blocking(move || {
        let (_bottle, game, _data_dir) = resolve_game(&game_id, &bottle_name)?;
        let version = games::with_plugin(&game_id, |plugin| {
            plugin.detect_game_version(&game.game_path)
        })
        .flatten();
        Ok(version)
    })
    .await
    .map_err(crate::format_join_error)?
}

/// Look up a captured Steam depot manifest for a specific game version.
/// Returns the depot download command if a manifest is found.
#[tauri::command]
pub async fn lookup_version_manifest(
    game_id: String,
    target_version: String,
    state: State<'_, AppState>,
) -> Result<Option<String>, String> {
    let db = state.db.clone();
    tokio::task::spawn_blocking(move || {
        match game_registry::lookup_manifest_for_version(&db, &game_id, &target_version) {
            Some(info) => Ok(Some(format!(
                "download_depot {} {} {}",
                info.app_id, info.depot_id, info.manifest_id
            ))),
            None => Ok(None),
        }
    })
    .await
    .map_err(crate::format_join_error)?
}

/// Get captured depot history for a game (all versions we've seen).
#[tauri::command]
pub async fn get_depot_history_cmd(
    game_id: String,
    state: State<'_, AppState>,
) -> Result<Vec<serde_json::Value>, String> {
    let db = state.db.clone();
    tokio::task::spawn_blocking(move || {
        let history = game_registry::get_depot_history(&db, &game_id);
        Ok(history
            .into_iter()
            .map(|(version, build_id, manifest_id)| {
                serde_json::json!({
                    "game_version": version,
                    "build_id": build_id,
                    "manifest_id": manifest_id,
                })
            })
            .collect())
    })
    .await
    .map_err(crate::format_join_error)?
}

#[tauri::command]
pub async fn sync_lua_mods(
    game_id: String,
    bottle_name: String,
) -> Result<(), String> {
    tokio::task::spawn_blocking(move || {
        let (_bottle, game, _data_dir) = resolve_game(&game_id, &bottle_name)?;
        if game_id == "hogwartslegacy" {
            crate::plugins::hogwarts_legacy::sync_mods_txt(&game.game_path)
        } else {
            Err("Lua mod management is only supported for Hogwarts Legacy".into())
        }
    })
    .await
    .map_err(crate::format_join_error)?
}

#[tauri::command]
pub async fn get_bottle_settings(bottle_name: String) -> Result<bottle_config::BottleSettings, String> {
    tokio::task::spawn_blocking(move || {
        let bottle = resolve_bottle(&bottle_name)?;
        bottle_config::get_bottle_settings(&bottle).map_err(|e| e.to_string())
    })
    .await
    .map_err(crate::format_join_error)?
}

#[tauri::command]
pub async fn get_bottle_setting_defs(
    bottle_name: String,
) -> Result<Vec<bottle_config::BottleSettingDef>, String> {
    tokio::task::spawn_blocking(move || {
        let bottle = resolve_bottle(&bottle_name)?;
        let settings = bottle_config::get_bottle_settings(&bottle).map_err(|e| e.to_string())?;
        Ok(bottle_config::get_setting_definitions(&settings))
    })
    .await
    .map_err(crate::format_join_error)?
}

#[tauri::command]
pub async fn set_bottle_setting(bottle_name: String, key: String, value: String) -> Result<(), String> {
    tokio::task::spawn_blocking(move || {
        let bottle = resolve_bottle(&bottle_name)?;
        bottle_config::set_bottle_setting(&bottle, &key, &value).map_err(|e| e.to_string())
    })
    .await
    .map_err(crate::format_join_error)?
}

#[tauri::command]
pub async fn get_installed_mods(
    game_id: String,
    bottle_name: String,
    state: State<'_, AppState>,
) -> Result<Vec<InstalledMod>, String> {
    let db = state.db.clone();
    tokio::task::spawn_blocking(move || {
        db.list_mods(&game_id, &bottle_name)
            .map_err(|e| e.to_string())
    })
    .await
    .map_err(crate::format_join_error)?
}

#[tauri::command]
pub async fn get_installed_mods_summary(
    game_id: String,
    bottle_name: String,
    state: State<'_, AppState>,
) -> Result<Vec<database::ModSummary>, String> {
    let db = state.db.clone();
    tokio::task::spawn_blocking(move || {
        db.list_mods_summary(&game_id, &bottle_name)
            .map_err(|e| e.to_string())
    })
    .await
    .map_err(|e| format!("Summary task failed: {e}"))?
}

/// Fetch a single mod's full details (including installed_files) for the detail panel.
#[tauri::command]
pub async fn get_mod_detail(mod_id: i64, state: State<'_, AppState>) -> Result<InstalledMod, String> {
    let db = state.db.clone();
    tokio::task::spawn_blocking(move || {
        db.get_mod(mod_id)
            .map_err(|e| e.to_string())?
            .ok_or_else(|| format!("Mod {} not found", mod_id))
    })
    .await
    .map_err(crate::format_join_error)?
}

#[tauri::command]
#[allow(clippy::too_many_arguments)]
pub async fn install_mod_cmd(
    app: AppHandle,
    archive_path: String,
    game_id: String,
    bottle_name: String,
    mod_name: Option<String>,
    mod_version: Option<String>,
    source_type: Option<String>,
    source_url: Option<String>,
    nexus_mod_id: Option<i64>,
    nexus_file_id: Option<i64>,
    replace_mod_id: Option<i64>,
    state: State<'_, AppState>,
) -> Result<InstalledMod, String> {
    check_game_lock(&state.game_locks, &game_id, &bottle_name)?;
    let _guard = crate::DeployGuard::try_acquire(state.deploy_in_progress.clone(), app.clone())?;
    let db = state.db.clone();
    let app = app.clone();
    tokio::task::spawn_blocking(move || {
        use progress::{InstallProgress, INSTALL_PROGRESS_EVENT};

        let archive = PathBuf::from(&archive_path);
        if !archive.exists() {
            return Err(format!("Archive not found: {}", archive_path));
        }

        let (bottle, game, data_dir) = resolve_game(&game_id, &bottle_name)?;
        let name = mod_name.unwrap_or_else(|| {
            archive
                .file_stem()
                .map(|s| s.to_string_lossy().into_owned())
                .unwrap_or_else(|| "Unknown Mod".to_string())
        });
        let version = mod_version.unwrap_or_default();

        // Emit: mod started
        let _ = app.emit(
            INSTALL_PROGRESS_EVENT,
            InstallProgress::ModStarted {
                mod_index: 0,
                total_mods: 1,
                mod_name: name.clone(),
            },
        );

        // Same Nexus file already installed, the file a pending update points
        // at, or an explicit "update this mod": replace the existing row in
        // place instead of adding a duplicate.
        let (plan, existing) = mod_updates::plan_install_for(
            &db,
            &game_id,
            &bottle_name,
            nexus_mod_id,
            nexus_file_id,
            replace_mod_id,
        )?;
        if let mod_updates::InstallPlan::Replace { mod_id: target, reason } = plan {
            let current = existing
                .iter()
                .find(|m| m.id == target)
                .ok_or_else(|| format!("Mod {target} not found"))?;
            log::info!("Installing '{}' replaces '{}' in place ({:?})", name, current.name, reason);
            let _ = app.emit(
                INSTALL_PROGRESS_EVENT,
                InstallProgress::StepChanged {
                    mod_index: 0,
                    step: "extracting".to_string(),
                    detail: Some(format!("Updating {}...", current.name)),
                },
            );
            let spec = mod_updates::ReplaceSpec {
                name: current.name.clone(),
                version: if version.is_empty() { current.version.clone() } else { version.clone() },
                archive_name: archive_path.clone(),
                nexus_ids: nexus_mod_id.map(|n| {
                    let file = nexus_file_id.or(if current.nexus_mod_id == Some(n) {
                        current.nexus_file_id
                    } else {
                        None
                    });
                    (n, file)
                }),
            };
            let result = mod_updates::replace_mod_in_place(
                &db, &game_id, &bottle_name, &game, &data_dir, target, &archive, &spec,
            );
            let installed = match result {
                Ok(m) => m,
                Err(e) => {
                    let _ = app.emit(
                        INSTALL_PROGRESS_EVENT,
                        InstallProgress::ModFailed {
                            mod_index: 0,
                            mod_name: current.name.clone(),
                            error: e.clone(),
                        },
                    );
                    return Err(e);
                }
            };
            if let Some(ref st) = source_type {
                if let Err(e) = db.set_mod_source(target, st, source_url.as_deref()) {
                    log::warn!("Failed to set source for mod {target}: {e}");
                }
            }
            if let Err(e) = crate::sync_plugins_for_game(&game, &bottle) {
                log::warn!("Plugin sync after updating '{}' failed: {e}", installed.name);
            }
            let _ = app.emit(
                INSTALL_PROGRESS_EVENT,
                InstallProgress::ModCompleted {
                    mod_index: 0,
                    mod_name: installed.name.clone(),
                    mod_id: target,
                    deployed_size: 0,
                    duration_ms: 0,
                },
            );
            return db
                .get_mod(target)
                .map_err(|e| e.to_string())?
                .ok_or_else(|| "Failed to retrieve installed mod".to_string());
        }

        // Step 1: Reserve DB record
        let _ = app.emit(
            INSTALL_PROGRESS_EVENT,
            InstallProgress::StepChanged {
                mod_index: 0,
                step: "preparing".to_string(),
                detail: Some("Reserving database entry...".to_string()),
            },
        );

        let next_priority = db
            .get_next_priority(&game_id, &bottle_name)
            .map_err(|e| e.to_string())?;
        let mod_id = db
            .add_mod(
                &game_id,
                &bottle_name,
                nexus_mod_id,
                &name,
                &version,
                &archive_path,
                &[],
            )
            .map_err(|e| {
                let _ = app.emit(
                    INSTALL_PROGRESS_EVENT,
                    InstallProgress::ModFailed {
                        mod_index: 0,
                        mod_name: name.clone(),
                        error: e.to_string(),
                    },
                );
                e.to_string()
            })?;
        db.set_mod_priority(mod_id, next_priority)
            .map_err(|e| e.to_string())?;
        if let Some(n) = nexus_mod_id {
            // Record the exact file so update checks and later installs of
            // the same file can find this row.
            db.set_nexus_ids(mod_id, n, nexus_file_id)
                .map_err(|e| e.to_string())?;
        }

        // Step 2: Extract and stage
        let _ = app.emit(
            INSTALL_PROGRESS_EVENT,
            InstallProgress::StepChanged {
                mod_index: 0,
                step: "extracting".to_string(),
                detail: Some(format!(
                    "Extracting {}...",
                    archive.file_name().unwrap_or_default().to_string_lossy()
                )),
            },
        );

        let staging_result =
            match staging::stage_mod(&archive, &game_id, &bottle_name, mod_id, &name) {
                Ok(r) => r,
                Err(e) => {
                    let _ = db.remove_mod(mod_id);
                    let _ = app.emit(
                        INSTALL_PROGRESS_EVENT,
                        InstallProgress::ModFailed {
                            mod_index: 0,
                            mod_name: name.clone(),
                            error: format!("Staging failed: {}", e),
                        },
                    );
                    return Err(format!("Staging failed: {}", e));
                }
            };

        // Step 3: Update DB with staging info
        let _ = app.emit(
            INSTALL_PROGRESS_EVENT,
            InstallProgress::StepChanged {
                mod_index: 0,
                step: "registering".to_string(),
                detail: Some(format!("Recording {} files...", staging_result.files.len())),
            },
        );

        db.set_staging_path(mod_id, &staging_result.staging_path.to_string_lossy())
            .map_err(|e| e.to_string())?;
        db.update_installed_files(mod_id, &staging_result.files)
            .map_err(|e| e.to_string())?;
        db.store_file_hashes(mod_id, &staging_result.hashes)
            .map_err(|e| e.to_string())?;

        // Step 3b: Auto-detect mod type and resolve deploy directory.
        //
        // Two layers, in order:
        //
        // 1. **Vortex mod types** — per-plugin `detect_mod_type_from_files`
        //    + `vortex_mod_types()`. Used by games whose plugin came from a
        //    Vortex extension (Witcher 3, etc.).
        //
        // 2. **mod_types registry** — archive-shape heuristics for games
        //    whose plugin returns `use_legacy_data_dir() == false` OR has
        //    no plugin at all (unknown / appmanifest-detected games).
        //    Routes BepInEx plugins to `BepInEx/plugins/<modname>/`, UE
        //    paks to `~mods/`, etc. See `crate::mod_types`.
        //
        // The Bethesda fast-path (plugin exists AND `use_legacy_data_dir`
        // is true, the default) skips both — mods MERGE into `Data`.
        let detected_mod_type = games::with_plugin(&game_id, |plugin| {
            plugin.detect_mod_type_from_files(&staging_result.files)
        })
        .flatten();

        // Layer 2: only consult the mod_types registry if the plugin
        // explicitly opts out OR there is no plugin for this game.
        let use_legacy = games::with_plugin(&game_id, |p| p.use_legacy_data_dir())
            .unwrap_or(false);

        let effective_dir = if let Some(ref mod_type_id) = detected_mod_type {
            // Look up the target path from registered vortex mod types
            let target = games::with_plugin(&game_id, |plugin| {
                plugin
                    .vortex_mod_types()
                    .into_iter()
                    .find(|t| t.id == *mod_type_id)
                    .map(|t| t.target_path)
            })
            .flatten();
            if let Some(rel_path) = target {
                let resolved = game.game_path.join(rel_path);
                log::debug!(
                    "Auto-detected mod type '{}' → deploying to {}",
                    mod_type_id,
                    resolved.display()
                );
                resolved
            } else {
                data_dir.clone()
            }
        } else if !use_legacy {
            // No Vortex hit, plugin opts out (or is missing). Use the
            // archive-shape registry.
            let target = mod_types::resolve_install_target(
                &game.game_path,
                &name,
                &staging_result.files,
            );
            log::info!(
                "Mod-type registry: '{}' → {} (per_mod_subfolder={})",
                target.type_id,
                target.target_dir.display(),
                target.per_mod_subfolder
            );
            target.target_dir
        } else {
            data_dir.clone()
        };

        // Step 4: Deploy from staging to game dir
        let _ = app.emit(
            INSTALL_PROGRESS_EVENT,
            InstallProgress::StepChanged {
                mod_index: 0,
                step: "deploying".to_string(),
                detail: Some("Creating hardlinks to game directory...".to_string()),
            },
        );

        // Decide deploy_target up front (used by both the deployer and the
        // per-mod row update below).
        let deploy_target_str = if effective_dir != data_dir { "custom" } else { "data" };

        if let Err(e) = deployer::deploy_mod(
            &db,
            &game_id,
            &bottle_name,
            mod_id,
            &staging_result.staging_path,
            &effective_dir,
            &staging_result.files,
            deploy_target_str,
        ) {
            let _ = staging::remove_staging(&staging_result.staging_path);
            let _ = db.remove_mod(mod_id);
            let _ = app.emit(
                INSTALL_PROGRESS_EVENT,
                InstallProgress::ModFailed {
                    mod_index: 0,
                    mod_name: name.clone(),
                    error: format!("Deploy failed: {}", e),
                },
            );
            return Err(format!("Deploy failed: {}", e));
        }

        // Update the per-mod stored deploy_target so toggle / redeploy use
        // the same target later.
        let _ = db.set_deploy_target_for_mod(mod_id, deploy_target_str);

        // Fire post-deploy hook
        if let Some(ref mod_type_id) = detected_mod_type {
            games::with_plugin(&game_id, |plugin| {
                plugin.on_mod_deployed(
                    &game.game_path,
                    Some(mod_type_id.as_str()),
                    &staging_result.files,
                );
            });
        }

        // Step 5: Sync plugins
        if crate::plugins::skyrim_plugins::supports_plugin_order(&game_id) {
            let _ = app.emit(
                INSTALL_PROGRESS_EVENT,
                InstallProgress::StepChanged {
                    mod_index: 0,
                    step: "syncing-plugins".to_string(),
                    detail: Some("Syncing plugin load order...".to_string()),
                },
            );
            crate::sync_plugins_logged(&game, &bottle, "mod install");
        }

        // Set source type if provided
        if let Some(ref st) = source_type {
            let _ = db.set_mod_source(mod_id, st, source_url.as_deref());
        }

        // Emit: mod completed
        let _ = app.emit(
            INSTALL_PROGRESS_EVENT,
            InstallProgress::ModCompleted {
                mod_index: 0,
                mod_name: name,
                mod_id,
                deployed_size: 0,
                duration_ms: 0,
            },
        );

        db.get_mod(mod_id)
            .map_err(|e| e.to_string())?
            .ok_or_else(|| "Failed to retrieve installed mod".to_string())
    })
    .await
    .map_err(crate::format_join_error)?
}

#[tauri::command]
pub async fn uninstall_mod(
    mod_id: i64,
    game_id: String,
    bottle_name: String,
    state: State<'_, AppState>,
) -> Result<Vec<String>, String> {
    check_game_lock(&state.game_locks, &game_id, &bottle_name)?;
    let db = state.db.clone();
    tokio::task::spawn_blocking(move || {
        let installed_mod = db
            .get_mod(mod_id)
            .map_err(|e| e.to_string())?
            .ok_or_else(|| format!("Mod with ID {} not found", mod_id))?;

        let (bottle, game, data_dir) = resolve_game(&game_id, &bottle_name)?;

        crate::auto_snapshot_before_destructive(
            &db,
            &game_id,
            &bottle_name,
            &format!("Before uninstalling '{}'", installed_mod.name),
        );

        // Disable the mod first so restore_next_winner won't re-deploy its files
        // during undeploy (it checks m.enabled when finding candidates).
        let _ = db.set_enabled(mod_id, false);

        // Remove deployed files from game directory
        let removed = if installed_mod.staging_path.is_some() {
            // Staged mod: undeploy via deployment manifest
            deployer::undeploy_mod(
                &db,
                &game_id,
                &bottle_name,
                mod_id,
                &data_dir,
                &game.game_path,
            )
            .map_err(|e| e.to_string())?
        } else {
            // Legacy mod: remove files directly
            installer::uninstall_mod_files(&data_dir, &installed_mod.installed_files)
                .map_err(|e| e.to_string())?
        };

        // Clean orphaned rollback staging directories before DB removal
        let _ = rollback::cleanup_mod_version_staging(&db, mod_id);

        // Remove staging directory if it exists
        if let Some(ref staging_path) = installed_mod.staging_path {
            let _ = staging::remove_staging(Path::new(staging_path));
        }

        // Remove from database (cascades to deployment_manifest, file_hashes; cleans profile_mods)
        db.remove_mod(mod_id).map_err(|e| e.to_string())?;

        // Sync Skyrim plugins if applicable
        // Self-gated: sync_plugins_for_game no-ops for games without plugin load order
        crate::sync_plugins_logged(&game, &bottle, "mod uninstall");

        // Post-undeploy hook (e.g. sync Mods.txt for HL Lua mods)
        games::with_plugin(&game_id, |plugin| {
            plugin.on_mod_undeployed(&game.game_path, None, &removed);
        });

        Ok(removed)
    })
    .await
    .map_err(crate::format_join_error)?
}

#[tauri::command]
pub async fn toggle_mod(
    mod_id: i64,
    game_id: String,
    bottle_name: String,
    enabled: bool,
    app: AppHandle,
    state: State<'_, AppState>,
) -> Result<(), String> {
    check_game_lock(&state.game_locks, &game_id, &bottle_name)?;
    let _guard = crate::DeployGuard::try_acquire(state.deploy_in_progress.clone(), app.clone())?;
    let db = state.db.clone();
    tokio::task::spawn_blocking(move || {
        let installed_mod = db
            .get_mod(mod_id)
            .map_err(|e| e.to_string())?
            .ok_or_else(|| format!("Mod with ID {} not found", mod_id))?;

        // Update DB flag
        db.set_enabled(mod_id, enabled).map_err(|e| e.to_string())?;

        // For staged mods, actually deploy/undeploy files
        if let Some(ref staging_path_str) = installed_mod.staging_path {
            let (bottle, game, data_dir) = resolve_game(&game_id, &bottle_name)?;
            let staging_path = PathBuf::from(staging_path_str);

            let op = if enabled {
                deploy_journal::JournalOp::Deploy
            } else {
                deploy_journal::JournalOp::Undeploy
            };
            let journal_id = deploy_journal::begin(&game_id, &bottle_name, op, &[mod_id])
                .unwrap_or_default();

            if enabled {
                // Re-deploy from staging using the mod's ORIGINAL deploy
                // target. Previously this always sent files to `data_dir`,
                // which broke BepInEx / UE / Vortex-routed mods after a
                // disable → enable round-trip.
                let files =
                    staging::list_staging_files(&staging_path).map_err(|e| e.to_string())?;
                let mod_target = db
                    .get_deploy_target_for_mod(mod_id)
                    .unwrap_or_else(|_| "data".to_string());
                let effective_dir = match mod_target.as_str() {
                    "root" => game.game_path.clone(),
                    "custom" => {
                        // Recompute from staged file shape — we don't store
                        // the custom path itself, only the kind.
                        let (dir, _) = resolve_effective_deploy_dir(
                            &game_id,
                            &game,
                            &data_dir,
                            "",
                            &files,
                        );
                        dir
                    }
                    _ => data_dir.clone(),
                };
                deployer::deploy_mod(
                    &db,
                    &game_id,
                    &bottle_name,
                    mod_id,
                    &staging_path,
                    &effective_dir,
                    &files,
                    &mod_target,
                )
                .map_err(|e| e.to_string())?;
            } else {
                // Undeploy (remove from game dir, keep staging intact)
                deployer::undeploy_mod(
                    &db,
                    &game_id,
                    &bottle_name,
                    mod_id,
                    &data_dir,
                    &game.game_path,
                )
                .map_err(|e| e.to_string())?;
            }

            let _ = deploy_journal::complete(&journal_id);

            // Sync Skyrim plugins if applicable
            // Self-gated: sync_plugins_for_game no-ops for games without plugin load order
            crate::sync_plugins_logged(&game, &bottle, "mod toggle");
        }
        // Legacy mods (no staging_path): only the DB flag changes

        Ok(())
    })
    .await
    .map_err(crate::format_join_error)?
}

/// Batch enable/disable mods. For bulk operations (>=5 mods), updates all DB
/// flags first then does a single `redeploy_all` pass instead of per-mod
/// deploy/undeploy — dramatically faster for large batches.
#[tauri::command]
pub async fn batch_toggle_mods(
    mod_ids: Vec<i64>,
    game_id: String,
    bottle_name: String,
    enabled: bool,
    app: AppHandle,
    state: State<'_, AppState>,
) -> Result<String, String> {
    check_game_lock(&state.game_locks, &game_id, &bottle_name)?;
    let _guard = crate::DeployGuard::try_acquire(state.deploy_in_progress.clone(), app.clone())?;
    let db = state.db.clone();
    tokio::task::spawn_blocking(move || {
        let (bottle, game, data_dir) = resolve_game(&game_id, &bottle_name)?;

        let total = mod_ids.len();
        let action = if enabled { "Enabling" } else { "Disabling" };

        // A bulk toggle overwrites every selected mod's enabled flag, which
        // erases deliberate per-mod choices (e.g. a mod disabled on purpose
        // before a bulk disable comes back on with the bulk re-enable).
        // Snapshot the full enabled-set first so it can be restored.
        snapshot_before_bulk_toggle(&db, &game_id, &bottle_name, total, enabled);

        const BATCH_REDEPLOY_THRESHOLD: usize = 5;

        if mod_ids.len() >= BATCH_REDEPLOY_THRESHOLD {
            // Fast path: batch DB updates then single redeploy_all
            let mut toggled: Vec<(i64, String)> = Vec::new();
            let mut errors: Vec<String> = Vec::new();

            for (i, mod_id) in mod_ids.iter().enumerate() {
                let installed_mod = match db.get_mod(*mod_id) {
                    Ok(Some(m)) => m,
                    Ok(None) => continue,
                    Err(e) => {
                        errors.push(format!("mod {}: {}", mod_id, e));
                        continue;
                    }
                };
                let _ = app.emit(
                    "bulk-operation-progress",
                    serde_json::json!({
                        "phase": "toggle",
                        "current": i + 1,
                        "total": total,
                        "message": format!("{} {}", action, &installed_mod.name),
                    }),
                );
                if installed_mod.enabled == enabled {
                    continue;
                }
                if let Err(e) = db.set_enabled(*mod_id, enabled) {
                    errors.push(format!("{}: {}", installed_mod.name, e));
                    continue;
                }
                toggled.push((*mod_id, installed_mod.name.clone()));
            }

            if !toggled.is_empty() {
                let _ = app.emit(
                    "bulk-operation-progress",
                    serde_json::json!({
                        "phase": "redeploy",
                        "current": 0,
                        "total": 1,
                        "message": format!("Redeploying {} mods...", toggled.len()),
                    }),
                );
                // Single redeploy pass for all enabled mods
                if let Err(e) =
                    deployer::redeploy_all(&db, &game_id, &bottle_name, &data_dir, &game.game_path)
                {
                    // Revert all DB flags on failure
                    for (mod_id, _) in &toggled {
                        let _ = db.set_enabled(*mod_id, !enabled);
                    }
                    return Err(format!(
                        "Redeploy failed after toggling {} mods: {}",
                        toggled.len(),
                        e
                    ));
                }
            }

            if crate::plugins::skyrim_plugins::supports_plugin_order(&game_id) {
                let _ = app.emit(
                    "bulk-operation-progress",
                    serde_json::json!({
                        "phase": "plugins",
                        "current": 0,
                        "total": 1,
                        "message": "Syncing plugins.txt...",
                    }),
                );
                if let Some(e) = crate::sync_plugins_logged(&game, &bottle, "bulk toggle") {
                    errors.push(format!("plugins.txt sync failed: {}", e));
                }
            }

            let count = toggled.len();
            let _ = app.emit("bulk-operation-progress", serde_json::json!({
            "phase": "done",
            "current": count,
            "total": count,
            "message": format!("{} {} mod{}", action, count, if count == 1 { "" } else { "s" }),
        }));
            if errors.is_empty() {
                Ok(format!("{}", count))
            } else {
                Err(format!(
                    "{} succeeded, {} failed: {}",
                    count,
                    errors.len(),
                    errors.join("; ")
                ))
            }
        } else {
            // Small batch: per-mod deploy/undeploy (preserves granular error reporting)
            let mut count = 0u32;
            let mut errors: Vec<String> = Vec::new();

            for mod_id in &mod_ids {
                let installed_mod = match db.get_mod(*mod_id) {
                    Ok(Some(m)) => m,
                    Ok(None) => continue,
                    Err(e) => {
                        errors.push(format!("mod {}: {}", mod_id, e));
                        continue;
                    }
                };
                if installed_mod.enabled == enabled {
                    continue;
                }

                if let Err(e) = db.set_enabled(*mod_id, enabled) {
                    errors.push(format!("{}: {}", installed_mod.name, e));
                    continue;
                }

                if let Some(ref staging_path_str) = installed_mod.staging_path {
                    let staging_path = PathBuf::from(staging_path_str);
                    let result: Result<(), String> = if enabled {
                        staging::list_staging_files(&staging_path)
                            .map_err(|e| e.to_string())
                            .and_then(|files| {
                                let mod_target = db
                                    .get_deploy_target_for_mod(*mod_id)
                                    .unwrap_or_else(|_| "data".to_string());
                                let effective_dir = match mod_target.as_str() {
                                    "root" => game.game_path.clone(),
                                    "custom" => {
                                        let (dir, _) = resolve_effective_deploy_dir(
                                            &game_id, &game, &data_dir, "", &files,
                                        );
                                        dir
                                    }
                                    _ => data_dir.clone(),
                                };
                                deployer::deploy_mod(
                                    &db,
                                    &game_id,
                                    &bottle_name,
                                    *mod_id,
                                    &staging_path,
                                    &effective_dir,
                                    &files,
                                    &mod_target,
                                )
                                .map(|_| ())
                                .map_err(|e| e.to_string())
                            })
                    } else {
                        deployer::undeploy_mod(
                            &db,
                            &game_id,
                            &bottle_name,
                            *mod_id,
                            &data_dir,
                            &game.game_path,
                        )
                        .map(|_| ())
                        .map_err(|e| e.to_string())
                    };
                    if let Err(e) = result {
                        let _ = db.set_enabled(*mod_id, !enabled);
                        errors.push(format!("{}: {}", installed_mod.name, e));
                        continue;
                    }
                }
                count += 1;
            }

            // Self-gated: sync_plugins_for_game no-ops for games without plugin load order
            if let Some(e) = crate::sync_plugins_logged(&game, &bottle, "batch toggle") {
                errors.push(format!("plugins.txt sync failed: {}", e));
            }

            if errors.is_empty() {
                Ok(format!("{}", count))
            } else {
                Err(format!(
                    "{} succeeded, {} failed: {}",
                    count,
                    errors.len(),
                    errors.join("; ")
                ))
            }
        }
    })
    .await
    .map_err(crate::format_join_error)?
}

/// Snapshot every mod's enabled flag + priority before a bulk toggle so the
/// previous enabled-set (including deliberate per-mod disables) can be
/// brought back with `restore_mod_snapshot`. Best-effort: failures are
/// logged by `auto_snapshot_before_destructive` and never block the toggle.
pub(crate) fn snapshot_before_bulk_toggle(
    db: &crate::database::ModDatabase,
    game_id: &str,
    bottle_name: &str,
    count: usize,
    enabled: bool,
) {
    let label = format!(
        "Before bulk {} of {} mod{}",
        if enabled { "enable" } else { "disable" },
        count,
        if count == 1 { "" } else { "s" }
    );
    log::info!(
        "Bulk toggle: snapshotting current enabled-set for {}/{} ({})",
        game_id,
        bottle_name,
        label
    );
    crate::auto_snapshot_before_destructive(db, game_id, bottle_name, &label);
}

#[tauri::command]
pub async fn get_plugin_order(
    game_id: String,
    bottle_name: String,
) -> Result<Vec<PluginEntry>, String> {
    tokio::task::spawn_blocking(move || {
        if !plugins::skyrim_plugins::supports_plugin_order(&game_id) {
            return Ok(vec![]);
        }

        let (bottle, game, _) = resolve_game(&game_id, &bottle_name)?;

        // Auto-sync plugins.txt with deployed files before reading.
        // This ensures all deployed plugins are marked enabled and stale
        // entries for removed plugins are cleaned up.
        crate::sync_plugins_for_game(&game, &bottle)?;

        // Get plugins file path via the plugin
        let plugins_file = games::with_plugin(&game_id, |plugin| {
            plugin.get_plugins_file(Path::new(&game.game_path), &bottle)
        })
        .flatten()
        .ok_or_else(|| "Could not determine plugins file location".to_string())?;

        if !plugins_file.exists() {
            return Ok(vec![]);
        }

        plugins::skyrim_plugins::read_plugins_txt(&plugins_file).map_err(|e| e.to_string())
    })
    .await
    .map_err(crate::format_join_error)?
}

#[tauri::command]
pub async fn download_from_nexus(
    nxm_url: String,
    game_id: String,
    bottle_name: String,
    auto_install: bool,
    app: AppHandle,
    state: State<'_, AppState>,
) -> Result<serde_json::Value, String> {
    let client = nexus_client().await?;

    let nxm = nexus::NXMLink::parse(&nxm_url).map_err(|e| e.to_string())?;

    // Cross-check: route the NXM link's game_domain against the games we
    // can detect. If it doesn't match any known game, fall back to the
    // user-supplied `game_id` (which the UI sourced from the active
    // profile) and log a warning. Mirrors Vortex InstallManager.ts
    // L1418-1450 — we don't fail the download just because we don't know
    // the game; we route to active and let the user confirm.
    {
        let known: Vec<(String, String)> = {
            let db = state.db.clone();
            // Avoid blocking the async runtime on the bottle scan; the
            // caller is awaiting so spawn_blocking is fine. We do this
            // inside a block so the result drops before the await below.
            tokio::task::spawn_blocking(move || {
                games::detect_all_games_with_custom(&db)
                    .into_iter()
                    .map(|g| (g.game_id.clone(), g.nexus_slug.clone()))
                    .collect::<Vec<_>>()
            })
            .await
            .unwrap_or_default()
        };
        let active = if game_id.is_empty() { None } else { Some(game_id.as_str()) };
        match nxm_handler::route_nxm_game(&nxm.game_slug, &known, active) {
            nxm_handler::NxmRoute::Recognized { game_id: matched } => {
                if !matched.eq_ignore_ascii_case(&game_id) {
                    log::warn!(
                        "NXM link declares game '{}' (matches '{}') but caller \
                         requested install into '{}'. Proceeding with caller's \
                         game per active selection.",
                        nxm.game_slug, matched, game_id
                    );
                }
            }
            nxm_handler::NxmRoute::Fallback { active_game_id, warning } => {
                log::warn!("{}", warning);
                debug_assert_eq!(active_game_id, game_id);
            }
            nxm_handler::NxmRoute::NoActiveGame { error } => {
                return Err(error);
            }
        }
    }

    // Name and version come from the specific file, not just the mod page:
    // pages often ship several files (main + optional patches) that would
    // otherwise all be listed under the page title.
    let (mod_name, mod_version) =
        nexus_file_identity(&client, &nxm.game_slug, nxm.mod_id, nxm.file_id).await?;

    // Download
    let cfg = config::get_config().map_err(|e| e.to_string())?;
    let download_dir = cfg
        .download_dir
        .clone()
        .map(PathBuf::from)
        .unwrap_or_else(config::downloads_dir);

    let archive_path = client
        .download_from_nxm(&nxm, &download_dir, None::<Box<dyn Fn(u64, u64) + Send>>)
        .await
        .map_err(|e| e.to_string())?;

    if auto_install {
        check_game_lock(&state.game_locks, &game_id, &bottle_name)?;
        let _guard =
            crate::DeployGuard::try_acquire(state.deploy_in_progress.clone(), app.clone())?;
        let db = state.db.clone();
        let req = NexusInstallRequest {
            game_id,
            bottle_name,
            archive_path,
            name: mod_name,
            version: mod_version,
            nexus_mod_id: nxm.mod_id,
            nexus_file_id: Some(nxm.file_id),
            source_url: format!(
                "https://www.nexusmods.com/{}/mods/{}",
                nxm.game_slug, nxm.mod_id
            ),
            replace_mod_id: None,
            delete_archive_after: auto_delete_archives(&cfg),
        };
        let installed =
            tokio::task::spawn_blocking(move || install_nexus_archive_blocking(&db, &req))
                .await
                .map_err(crate::format_join_error)??;
        Ok(serde_json::to_value(installed).map_err(|e| e.to_string())?)
    } else {
        // Tell the user up front whether confirming will update or reinstall
        // an installed mod, or add a second file from the same page.
        let db = state.db.clone();
        let (gid, bn, nexus_mod_id, file_id) =
            (game_id.clone(), bottle_name.clone(), nxm.mod_id, nxm.file_id);
        let preview = tokio::task::spawn_blocking(move || {
            mod_updates::plan_install_for(&db, &gid, &bn, Some(nexus_mod_id), Some(file_id), None)
                .map(|(plan, existing)| mod_updates::describe_plan(&plan, &existing))
        })
        .await
        .map_err(crate::format_join_error)?
        .unwrap_or_else(|e| {
            log::warn!("Could not plan NXM install: {e}");
            mod_updates::InstallPreview::default()
        });
        Ok(serde_json::json!({
            "downloaded": archive_path.to_string_lossy(),
            "mod_name": mod_name,
            "mod_version": mod_version,
            "nexus_mod_id": nxm.mod_id,
            "nexus_file_id": nxm.file_id,
            "replaces_mod_id": preview.replaces_mod_id,
            "install_note": preview.note,
        }))
    }
}

fn auto_delete_archives(cfg: &AppConfig) -> bool {
    cfg.extra
        .get("auto_delete_archives")
        .and_then(|v| v.as_str())
        == Some("true")
}

/// Name and version for a mod row installed from one Nexus file.
///
/// Uses the mod page for the title and the file entry (metadata only, no
/// download) for the file's own name, version and category. Falls back to
/// the page alone if the file list can't be fetched.
pub(crate) async fn nexus_file_identity(
    client: &nexus::NexusClient,
    game_slug: &str,
    nexus_mod_id: i64,
    file_id: i64,
) -> Result<(String, String), String> {
    let mod_info = client
        .get_mod(game_slug, nexus_mod_id)
        .await
        .map_err(|e| e.to_string())?;
    let page_name = mod_info
        .get("name")
        .and_then(|v| v.as_str())
        .unwrap_or("Unknown Mod")
        .to_string();
    let page_version = mod_info
        .get("version")
        .and_then(|v| v.as_str())
        .unwrap_or("")
        .to_string();

    let file = match client.get_mod_files_with_updates(game_slug, nexus_mod_id).await {
        Ok((files, _)) => mod_updates::parse_file_entries(&files)
            .into_iter()
            .find(|f| f.file_id == file_id),
        Err(e) => {
            log::warn!(
                "Could not fetch the file list of Nexus mod {nexus_mod_id} \
                 (naming from the mod page): {e}"
            );
            None
        }
    };
    let name = mod_updates::display_name_for_file(&page_name, file.as_ref());
    let version = file
        .as_ref()
        .map(|f| f.version.trim().to_string())
        .filter(|v| !v.is_empty())
        .unwrap_or(page_version);
    Ok((name, version))
}

/// A Nexus archive that is downloaded and ready to install.
pub(crate) struct NexusInstallRequest {
    pub game_id: String,
    pub bottle_name: String,
    pub archive_path: PathBuf,
    pub name: String,
    pub version: String,
    pub nexus_mod_id: i64,
    pub nexus_file_id: Option<i64>,
    pub source_url: String,
    pub replace_mod_id: Option<i64>,
    pub delete_archive_after: bool,
}

/// Install a downloaded Nexus archive, replacing the installed copy in place
/// when it is the same file, the pending update of a mod, or an explicitly
/// requested update. Otherwise adds a new mod with its Nexus mod and file ids
/// recorded. The caller holds the `DeployGuard`.
pub(crate) fn install_nexus_archive_blocking(
    db: &database::ModDatabase,
    req: &NexusInstallRequest,
) -> Result<InstalledMod, String> {
    let (bottle, game, data_dir) = resolve_game(&req.game_id, &req.bottle_name)?;
    let (plan, existing) = mod_updates::plan_install_for(
        db,
        &req.game_id,
        &req.bottle_name,
        Some(req.nexus_mod_id),
        req.nexus_file_id,
        req.replace_mod_id,
    )?;

    let installed = match plan {
        mod_updates::InstallPlan::Replace { mod_id, reason } => {
            let current = existing
                .iter()
                .find(|m| m.id == mod_id)
                .ok_or_else(|| format!("Mod {mod_id} not found"))?;
            log::info!(
                "Nexus install of mod {} file {:?} replaces '{}' in place ({:?})",
                req.nexus_mod_id,
                req.nexus_file_id,
                current.name,
                reason
            );
            let spec = mod_updates::ReplaceSpec {
                name: current.name.clone(),
                version: req.version.clone(),
                archive_name: req.archive_path.to_string_lossy().into_owned(),
                nexus_ids: Some((req.nexus_mod_id, req.nexus_file_id)),
            };
            let installed = mod_updates::replace_mod_in_place(
                db,
                &req.game_id,
                &req.bottle_name,
                &game,
                &data_dir,
                mod_id,
                &req.archive_path,
                &spec,
            )?;
            if let Err(e) = db.set_mod_source(mod_id, "nexus", Some(&req.source_url)) {
                log::warn!("Failed to set source for mod {mod_id}: {e}");
            }
            installed
        }
        mod_updates::InstallPlan::New { siblings } => {
            if !siblings.is_empty() {
                log::info!(
                    "Installing another file ({:?}) from Nexus mod {} alongside mod ids {:?}",
                    req.nexus_file_id,
                    req.nexus_mod_id,
                    siblings
                );
            }
            install_new_nexus_mod(db, req, &game, &data_dir)?
        }
    };

    // Self-gated: sync_plugins_for_game no-ops for games without plugin load order
    if let Err(e) = crate::sync_plugins_for_game(&game, &bottle) {
        log::warn!("Plugin sync after installing '{}' failed: {e}", installed.name);
    }

    if req.delete_archive_after {
        if let Err(e) = std::fs::remove_file(&req.archive_path) {
            log::warn!("Failed to auto-delete {}: {e}", req.archive_path.display());
        }
    }

    Ok(installed)
}

fn install_new_nexus_mod(
    db: &database::ModDatabase,
    req: &NexusInstallRequest,
    game: &DetectedGame,
    data_dir: &Path,
) -> Result<InstalledMod, String> {
    let next_priority = db
        .get_next_priority(&req.game_id, &req.bottle_name)
        .map_err(|e| e.to_string())?;
    let mod_id = db
        .add_mod(
            &req.game_id,
            &req.bottle_name,
            Some(req.nexus_mod_id),
            &req.name,
            &req.version,
            &req.archive_path.to_string_lossy(),
            &[],
        )
        .map_err(|e| e.to_string())?;
    let cleanup_row = |db: &database::ModDatabase| {
        if let Err(e) = db.remove_mod(mod_id) {
            log::warn!("Failed to remove half-installed mod {mod_id}: {e}");
        }
    };
    if let Err(e) = db
        .set_mod_priority(mod_id, next_priority)
        .and_then(|_| db.set_nexus_ids(mod_id, req.nexus_mod_id, req.nexus_file_id))
        .and_then(|_| db.set_mod_source(mod_id, "nexus", Some(&req.source_url)))
    {
        cleanup_row(db);
        return Err(e.to_string());
    }

    let staging_result =
        match staging::stage_mod(&req.archive_path, &req.game_id, &req.bottle_name, mod_id, &req.name) {
            Ok(r) => r,
            Err(e) => {
                cleanup_row(db);
                return Err(format!("Staging failed: {}", e));
            }
        };

    db.set_staging_path(mod_id, &staging_result.staging_path.to_string_lossy())
        .map_err(|e| e.to_string())?;
    db.update_installed_files(mod_id, &staging_result.files)
        .map_err(|e| e.to_string())?;
    db.store_file_hashes(mod_id, &staging_result.hashes)
        .map_err(|e| e.to_string())?;

    // Same routing as the manual install path (BepInEx plugins, UE ~mods/,
    // Vortex mod types, ...).
    let (effective_dir, _routed_type) = resolve_effective_deploy_dir(
        &req.game_id,
        game,
        data_dir,
        &req.name,
        &staging_result.files,
    );
    let deploy_target_str = if effective_dir != data_dir { "custom" } else { "data" };
    if let Err(e) = deployer::deploy_mod(
        db,
        &req.game_id,
        &req.bottle_name,
        mod_id,
        &staging_result.staging_path,
        &effective_dir,
        &staging_result.files,
        deploy_target_str,
    ) {
        if let Err(e2) = staging::remove_staging(&staging_result.staging_path) {
            log::warn!("Failed to remove staging after failed deploy: {e2}");
        }
        cleanup_row(db);
        return Err(format!("Deploy failed: {}", e));
    }
    if let Err(e) = db.set_deploy_target_for_mod(mod_id, deploy_target_str) {
        log::warn!("Failed to store deploy target for mod {mod_id}: {e}");
    }

    if let Some(mod_type) = games::with_plugin(&req.game_id, |plugin| {
        plugin.detect_mod_type_from_files(&staging_result.files)
    })
    .flatten()
    {
        games::with_plugin(&req.game_id, |plugin| {
            plugin.on_mod_deployed(&game.game_path, Some(mod_type.as_str()), &staging_result.files);
        });
    }

    db.get_mod(mod_id)
        .map_err(|e| e.to_string())?
        .ok_or_else(|| "Failed to retrieve installed mod".to_string())
}

/// Check if the current user has Nexus Mods premium/supporter status.
/// Used by the frontend to determine download workflows.
#[tauri::command]
pub async fn is_nexus_premium() -> Result<bool, String> {
    let method = oauth::get_auth_method_refreshed().await;
    match method {
        oauth::AuthMethod::ApiKey(key) => {
            let client = nexus::NexusClient::new(key);
            Ok(client.is_premium().await)
        }
        oauth::AuthMethod::OAuth(tokens) => {
            let user = oauth::parse_user_info(&tokens.access_token).map_err(|e| e.to_string())?;
            Ok(user.is_premium)
        }
        oauth::AuthMethod::None => Ok(false),
    }
}

#[tauri::command]
pub async fn get_config() -> Result<AppConfig, String> {
    tokio::task::spawn_blocking(move || config::get_config().map_err(|e| e.to_string()))
        .await
        .map_err(crate::format_join_error)?
}

#[tauri::command]
pub async fn set_config_value(key: String, value: String) -> Result<(), String> {
    // The CrossOver pin chooses which wine binary runs; it can only be set
    // through `set_bottle_crossover_install`, which validates it.
    if key.starts_with(crate::crossover_install::OVERRIDE_KEY_PREFIX) {
        return Err("Use the CrossOver install setting to change this".to_string());
    }
    tokio::task::spawn_blocking(move || {
        config::set_config_value(&key, &value).map_err(|e| e.to_string())
    })
    .await
    .map_err(crate::format_join_error)?
}


// --- Download Archive Management ---

#[tauri::command]
pub async fn list_download_archives() -> Result<Vec<serde_json::Value>, String> {
    tokio::task::spawn_blocking(move || {
        let cfg = config::get_config().map_err(|e| e.to_string())?;
        let dir = cfg
            .download_dir
            .map(PathBuf::from)
            .unwrap_or_else(config::downloads_dir);

        if !dir.exists() {
            return Ok(Vec::new());
        }

        let mut archives = Vec::new();
        let entries = std::fs::read_dir(&dir).map_err(|e| e.to_string())?;
        for entry in entries {
            let entry = entry.map_err(|e| e.to_string())?;
            let path = entry.path();

            // Only include archive files
            let ext = path
                .extension()
                .and_then(|e| e.to_str())
                .unwrap_or("")
                .to_lowercase();
            if !["zip", "7z", "rar", "gz", "tar"].contains(&ext.as_str()) {
                continue;
            }

            let metadata = std::fs::metadata(&path).map_err(|e| e.to_string())?;
            let modified = metadata
                .modified()
                .ok()
                .and_then(|t| t.duration_since(std::time::UNIX_EPOCH).ok())
                .map(|d| d.as_secs())
                .unwrap_or(0);

            archives.push(serde_json::json!({
                "filename": path.file_name().unwrap_or_default().to_string_lossy(),
                "path": path.to_string_lossy(),
                "size_bytes": metadata.len(),
                "modified_at": modified,
            }));
        }

        // Sort newest first
        archives.sort_by(|a, b| {
            let a_time = a["modified_at"].as_u64().unwrap_or(0);
            let b_time = b["modified_at"].as_u64().unwrap_or(0);
            b_time.cmp(&a_time)
        });

        Ok(archives)
    })
    .await
    .map_err(crate::format_join_error)?
}

#[tauri::command]
pub async fn delete_download_archive(path: String) -> Result<(), String> {
    tokio::task::spawn_blocking(move || {
        let archive_path = PathBuf::from(&path);
        if !archive_path.exists() {
            return Err("File not found".to_string());
        }
        // Safety: canonicalize to resolve symlinks before checking containment
        let canonical_archive = archive_path
            .canonicalize()
            .map_err(|e| format!("Cannot resolve path: {e}"))?;
        let cfg = config::get_config().map_err(|e| e.to_string())?;
        let downloads = cfg
            .download_dir
            .map(PathBuf::from)
            .unwrap_or_else(config::downloads_dir);
        let canonical_downloads = downloads
            .canonicalize()
            .map_err(|e| format!("Invalid downloads directory: {e}"))?;
        if !canonical_archive.starts_with(&canonical_downloads) {
            return Err("Cannot delete files outside the downloads directory".to_string());
        }
        // Only delete regular files, not directories or symlinks
        if !canonical_archive.is_file() {
            return Err("Path is not a regular file".to_string());
        }
        std::fs::remove_file(&canonical_archive).map_err(|e| e.to_string())
    })
    .await
    .map_err(crate::format_join_error)?
}

#[tauri::command]
pub async fn get_downloads_stats() -> Result<serde_json::Value, String> {
    tokio::task::spawn_blocking(move || {
        let cfg = config::get_config().map_err(|e| e.to_string())?;
        let dir = cfg
            .download_dir
            .map(PathBuf::from)
            .unwrap_or_else(config::downloads_dir);

        if !dir.exists() {
            return Ok(serde_json::json!({
                "total_size_bytes": 0,
                "archive_count": 0,
                "directory": dir.to_string_lossy(),
            }));
        }

        let mut total_size: u64 = 0;
        let mut count: u64 = 0;
        if let Ok(entries) = std::fs::read_dir(&dir) {
            for entry in entries.flatten() {
                let path = entry.path();
                let ext = path
                    .extension()
                    .and_then(|e| e.to_str())
                    .unwrap_or("")
                    .to_lowercase();
                if ["zip", "7z", "rar", "gz", "tar"].contains(&ext.as_str()) {
                    if let Ok(meta) = std::fs::metadata(&path) {
                        total_size += meta.len();
                        count += 1;
                    }
                }
            }
        }

        Ok(serde_json::json!({
            "total_size_bytes": total_size,
            "archive_count": count,
            "directory": dir.to_string_lossy(),
        }))
    })
    .await
    .map_err(crate::format_join_error)?
}

#[tauri::command]
pub async fn clear_all_download_archives() -> Result<u64, String> {
    tokio::task::spawn_blocking(move || {
        let cfg = config::get_config().map_err(|e| e.to_string())?;
        let dir = cfg
            .download_dir
            .map(PathBuf::from)
            .unwrap_or_else(config::downloads_dir);

        if !dir.exists() {
            return Ok(0);
        }

        let mut deleted = 0u64;
        if let Ok(entries) = std::fs::read_dir(&dir) {
            for entry in entries.flatten() {
                let path = entry.path();
                let ext = path
                    .extension()
                    .and_then(|e| e.to_str())
                    .unwrap_or("")
                    .to_lowercase();
                if ["zip", "7z", "rar", "gz", "tar"].contains(&ext.as_str())
                    && std::fs::remove_file(&path).is_ok()
                {
                    deleted += 1;
                }
            }
        }

        Ok(deleted)
    })
    .await
    .map_err(crate::format_join_error)?
}

#[derive(Clone, Debug, Serialize)]
pub struct OrphanedDownload {
    path: String,
    filename: String,
    size_bytes: u64,
}

#[tauri::command]
pub async fn find_orphaned_downloads(
    state: State<'_, AppState>,
) -> Result<Vec<OrphanedDownload>, String> {
    let db = state.db.clone();
    tokio::task::spawn_blocking(move || {
        let cfg = config::get_config().map_err(|e| e.to_string())?;
        let dir = cfg
            .download_dir
            .map(PathBuf::from)
            .unwrap_or_else(config::downloads_dir);

        if !dir.exists() {
            return Ok(Vec::new());
        }

        // 1. List all archive files on disk
        let mut disk_files: Vec<(String, String, u64)> = Vec::new(); // (path, filename, size)
        let entries = std::fs::read_dir(&dir).map_err(|e| e.to_string())?;
        for entry in entries.flatten() {
            let path = entry.path();
            let ext = path
                .extension()
                .and_then(|e| e.to_str())
                .unwrap_or("")
                .to_lowercase();
            if !["zip", "7z", "rar", "gz", "tar"].contains(&ext.as_str()) {
                continue;
            }
            let size = std::fs::metadata(&path).map(|m| m.len()).unwrap_or(0);
            let filename = path
                .file_name()
                .unwrap_or_default()
                .to_string_lossy()
                .to_string();
            disk_files.push((path.to_string_lossy().to_string(), filename, size));
        }

        // 2. Get all archive names referenced by installed mods
        let installed_names = db.get_all_archive_names().map_err(|e| e.to_string())?;

        // 3. Get all download registry records
        let registry_records = db.get_all_download_records().map_err(|e| e.to_string())?;
        let _registry_names: std::collections::HashSet<String> = registry_records
            .iter()
            .map(|r| r.archive_name.clone())
            .collect();

        // 4. Get download IDs with collection refs
        let ids_with_refs = db.get_download_ids_with_refs().map_err(|e| e.to_string())?;

        // 5. A file is orphaned if:
        //    - NOT referenced by any installed mod's archive_name AND
        //    - (NOT in download_registry OR in registry but has zero collection refs)
        let mut orphans = Vec::new();
        for (path, filename, size) in &disk_files {
            if installed_names.contains(filename) {
                continue;
            }
            // Check if it's in the registry with collection refs
            let has_live_ref = registry_records.iter().any(|r| {
                r.archive_name == *filename && ids_with_refs.contains(&r.id)
            });
            if has_live_ref {
                continue;
            }
            orphans.push(OrphanedDownload {
                path: path.clone(),
                filename: filename.clone(),
                size_bytes: *size,
            });
        }

        Ok(orphans)
    })
    .await
    .map_err(crate::format_join_error)?
}

#[tauri::command]
pub async fn delete_orphaned_downloads(
    paths: Vec<String>,
    state: State<'_, AppState>,
) -> Result<u64, String> {
    let db = state.db.clone();
    tokio::task::spawn_blocking(move || {
        let cfg = config::get_config().map_err(|e| e.to_string())?;
        let downloads = cfg
            .download_dir
            .map(PathBuf::from)
            .unwrap_or_else(config::downloads_dir);
        let canonical_downloads = downloads
            .canonicalize()
            .map_err(|e| format!("Invalid downloads directory: {e}"))?;

        let mut deleted = 0u64;
        for path_str in &paths {
            let archive_path = PathBuf::from(path_str);
            if !archive_path.exists() {
                continue;
            }
            let canonical = match archive_path.canonicalize() {
                Ok(c) => c,
                Err(_) => continue,
            };
            if !canonical.starts_with(&canonical_downloads) {
                continue;
            }
            if !canonical.is_file() {
                continue;
            }
            // Clean up registry entry if present
            let filename = canonical
                .file_name()
                .unwrap_or_default()
                .to_string_lossy()
                .to_string();
            if let Ok(Some(record)) = db.find_download_by_name(&filename) {
                let _ = db.delete_download_record(record.id);
            }
            if std::fs::remove_file(&canonical).is_ok() {
                deleted += 1;
            }
        }
        Ok(deleted)
    })
    .await
    .map_err(crate::format_join_error)?
}

/// Fetch a game icon and cache it locally. Returns a base64-encoded data URL.
///
/// Icon sources (tried in order):
/// 1. Disk cache (instant, no network)
/// 2. SteamGridDB Icons API — most popular transparent PNG icon
/// 3. Steam CDN logo fallback
///
/// Works for ANY game with a Steam App ID in the registry (84+ games).
#[tauri::command]
pub async fn get_game_logo(
    game_id: String,
    steam_app_id: Option<String>,
) -> Result<Option<String>, String> {
    let icon_dir = config::cache_dir().join("game-icons");
    let cached_path = icon_dir.join(format!("{game_id}.png"));

    // 1. Return cached version if it exists (instant)
    if cached_path.exists() {
        let bytes = std::fs::read(&cached_path).map_err(|e| e.to_string())?;
        if bytes.len() >= 4 {
            let b64 = base64_encode(&bytes);
            let mime = if &bytes[..4] == b"\x89PNG" {
                "image/png"
            } else {
                "image/jpeg"
            };
            return Ok(Some(format!("data:{mime};base64,{b64}")));
        }
    }

    // Steam App ID resolution priority:
    //   1. Frontend-supplied (DetectedGame.steam_app_id from the appmanifest
    //      scanner — covers Steam-installed games not in the bundled registry).
    //   2. Bundled Vortex game registry entry.
    //   3. Curated Vortex extension index by id or nexus_slug.
    let steam_app_id = steam_app_id
        .as_deref()
        .and_then(|s| s.parse::<u32>().ok())
        .or_else(|| {
            game_registry::get_game_entry(&game_id)
                .and_then(|e| e.steam_id.as_deref())
                .and_then(|s| s.parse::<u32>().ok())
        })
        .or_else(|| {
            crate::vortex_index::all_entries()
                .iter()
                .find(|e| e.id == game_id || e.nexus_slug == game_id)
                .and_then(|e| e.steam_app_id.parse::<u32>().ok())
        });

    let client = reqwest::Client::builder()
        .user_agent(format!("Corkscrew/{}", env!("CARGO_PKG_VERSION")))
        .timeout(std::time::Duration::from_secs(10))
        .build()
        .map_err(|e| e.to_string())?;

    // 2. Try SteamGridDB Icons API (transparent PNG, sorted by popularity)
    if let Some(app_id) = steam_app_id {
        if let Some(bytes) = fetch_steamgriddb_icon(&client, app_id).await {
            std::fs::create_dir_all(&icon_dir).map_err(|e| e.to_string())?;
            std::fs::write(&cached_path, &bytes).map_err(|e| e.to_string())?;
            let b64 = base64_encode(&bytes);
            return Ok(Some(format!("data:image/png;base64,{b64}")));
        }
    }

    // 3. Fall back to Steam CDN header capsule (square-ish, 460x215)
    //    Skip the wide logo.png (640x360) — it looks wrong in icon slots.
    if let Some(app_id) = steam_app_id {
        let url = format!(
            "https://cdn.cloudflare.steamstatic.com/steam/apps/{app_id}/header.jpg"
        );
        if let Ok(response) = client.get(&url).send().await {
            if response.status().is_success() {
                if let Ok(bytes) = response.bytes().await {
                    if bytes.len() >= 4 {
                        std::fs::create_dir_all(&icon_dir).map_err(|e| e.to_string())?;
                        std::fs::write(&cached_path, &bytes).map_err(|e| e.to_string())?;
                        let b64 = base64_encode(&bytes);
                        let mime = if &bytes[..4] == b"\x89PNG" {
                            "image/png"
                        } else {
                            "image/jpeg"
                        };
                        return Ok(Some(format!("data:{mime};base64,{b64}")));
                    }
                }
            }
        }
    }

    Ok(None)
}

/// Fetch the most popular transparent icon from SteamGridDB for a Steam app.
///
/// Uses the SteamGridDB API v2:
/// 1. Look up the SteamGridDB game ID from the Steam App ID
/// 2. Fetch icons sorted by score, filtered to PNG only
/// 3. Download the top-scoring icon image
pub async fn fetch_steamgriddb_icon(client: &reqwest::Client, steam_app_id: u32) -> Option<Vec<u8>> {
    let api_key = config::get_config()
        .ok()
        .and_then(|c| {
            let val = c.extra.get("steamgriddb_api_key")?;
            val.as_str().map(String::from)
        })
        .unwrap_or_default();

    if api_key.is_empty() {
        return None;
    }

    // Step 1: Get SteamGridDB game ID from Steam App ID
    let game_url = format!(
        "https://www.steamgriddb.com/api/v2/games/steam/{steam_app_id}"
    );
    let game_resp = client
        .get(&game_url)
        .header("Authorization", format!("Bearer {api_key}"))
        .send()
        .await
        .ok()?;

    if !game_resp.status().is_success() {
        return None;
    }

    let game_json: serde_json::Value = game_resp.json().await.ok()?;
    let sgdb_game_id = game_json
        .get("data")
        .and_then(|d| d.get("id"))
        .and_then(|id| id.as_u64())?;

    // Step 2: Fetch icons — PNG, sorted by score (most popular first)
    let icons_url = format!(
        "https://www.steamgriddb.com/api/v2/icons/game/{sgdb_game_id}?types=static&mimes=image/png&nsfw=false&humor=false&limit=1"
    );
    let icons_resp = client
        .get(&icons_url)
        .header("Authorization", format!("Bearer {api_key}"))
        .send()
        .await
        .ok()?;

    if !icons_resp.status().is_success() {
        return None;
    }

    let icons_json: serde_json::Value = icons_resp.json().await.ok()?;
    let icon_url = icons_json
        .get("data")
        .and_then(|d| d.as_array())
        .and_then(|arr| arr.first())
        .and_then(|icon| icon.get("url"))
        .and_then(|u| u.as_str())?;

    // Step 3: Download the actual icon image
    let img_resp = client.get(icon_url).send().await.ok()?;
    if !img_resp.status().is_success() {
        return None;
    }

    let bytes = img_resp.bytes().await.ok()?;

    let bytes = bytes.to_vec();

    // Verify it's a valid PNG
    if bytes.len() < 8 || &bytes[..4] != b"\x89PNG" {
        return None;
    }

    Some(bytes)
}

/// Simple base64 encoder (avoids adding a dependency).
pub fn base64_encode(input: &[u8]) -> String {
    const CHARS: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";
    let mut out = String::with_capacity(input.len().div_ceil(3) * 4);
    let mut i = 0;
    while i + 2 < input.len() {
        let b0 = input[i] as u32;
        let b1 = input[i + 1] as u32;
        let b2 = input[i + 2] as u32;
        let triple = (b0 << 16) | (b1 << 8) | b2;
        out.push(CHARS[((triple >> 18) & 0x3F) as usize] as char);
        out.push(CHARS[((triple >> 12) & 0x3F) as usize] as char);
        out.push(CHARS[((triple >> 6) & 0x3F) as usize] as char);
        out.push(CHARS[(triple & 0x3F) as usize] as char);
        i += 3;
    }
    match input.len() - i {
        2 => {
            let b0 = input[i] as u32;
            let b1 = input[i + 1] as u32;
            let triple = (b0 << 16) | (b1 << 8);
            out.push(CHARS[((triple >> 18) & 0x3F) as usize] as char);
            out.push(CHARS[((triple >> 12) & 0x3F) as usize] as char);
            out.push(CHARS[((triple >> 6) & 0x3F) as usize] as char);
            out.push('=');
        }
        1 => {
            let b0 = input[i] as u32;
            let triple = b0 << 16;
            out.push(CHARS[((triple >> 18) & 0x3F) as usize] as char);
            out.push(CHARS[((triple >> 12) & 0x3F) as usize] as char);
            out.push('=');
            out.push('=');
        }
        _ => {}
    }
    out
}

/// User-facing summary of a pre-launch self-heal, or `None` when nothing
/// needed attention.
fn self_heal_warning(report: &deployer::SelfHealReport) -> Option<String> {
    fn sample(paths: &[String]) -> String {
        const SHOWN: usize = 3;
        let mut s = paths.iter().take(SHOWN).cloned().collect::<Vec<_>>().join(", ");
        if paths.len() > SHOWN {
            s.push_str(&format!(", and {} more", paths.len() - SHOWN));
        }
        s
    }
    let mut parts = Vec::new();
    if !report.restored.is_empty() {
        parts.push(format!(
            "Restored {} missing mod file{} before launch ({}). Corkscrew re-deploys files it \
             manages; to remove one for good, disable or uninstall its mod.",
            report.restored.len(),
            if report.restored.len() == 1 { "" } else { "s" },
            sample(&report.restored)
        ));
    }
    if !report.unrecoverable.is_empty() {
        parts.push(format!(
            "{} managed mod file{} missing and could not be restored from staging ({}). \
             Reinstall the affected mod to fix this.",
            report.unrecoverable.len(),
            if report.unrecoverable.len() == 1 { " is" } else { "s are" },
            sample(&report.unrecoverable)
        ));
    }
    (!parts.is_empty()).then(|| parts.join(" "))
}

/// Make sure Steam's launch options start the game's script extender
/// (see `steam_integration::patch_launch_options`). Steam must be closed to
/// change them, so this only fails when they aren't set yet and Steam is
/// running.
/// For a plain launch, take the script extender back out of Steam's launch
/// options. Returns a note for the user when that isn't possible right now.
fn clear_extender_launch_options(game_id: &str) -> Option<String> {
    use crate::steam_integration as si;
    let info = si::detect_steam_installation()?;
    let patched = si::get_launch_options_status(&info)
        .into_iter()
        .any(|s| s.game_id == game_id && s.patched);
    if !patched {
        return None;
    }
    match si::unpatch_launch_options(&info, game_id) {
        Ok(()) => None,
        Err(_) => Some(
            "Steam's launch options still start the script extender. Quit Steam and launch again \
             to start the game without it."
                .to_string(),
        ),
    }
}

fn ensure_extender_launch_options(game_id: &str) -> Result<(), String> {
    use crate::steam_integration as si;
    let info = si::detect_steam_installation()
        .ok_or_else(|| "Couldn't find the Steam client to set launch options".to_string())?;
    let already = si::get_launch_options_status(&info)
        .into_iter()
        .any(|s| s.game_id == game_id && s.patched);
    if already {
        return Ok(());
    }
    si::patch_launch_options(&info, game_id).map_err(|e| e.to_string())
}

#[tauri::command]
pub async fn launch_game_cmd(
    game_id: String,
    bottle_name: String,
    use_skse: bool,
    state: State<'_, AppState>,
) -> Result<LaunchResult, String> {
    let db = state.db.clone();
    let game_locks = state.game_locks.clone();
    if state.deploy_in_progress.load(std::sync::atomic::Ordering::Relaxed) {
        return Err("Cannot launch game while deployment is in progress. Please wait for the deployment to finish.".to_string());
    }
    tokio::task::spawn_blocking(move || {
    let launch_start = Instant::now();
    let (bottle, game, _) = resolve_game(&game_id, &bottle_name)?;
    let game_path = PathBuf::from(&game.game_path);
    let data_dir_check = PathBuf::from(&game.data_dir);

    // Steam Play games (Proton on Linux, NotProton on macOS) must be started
    // by the Steam client so they get its Steam bridge; running the exe under
    // Wine directly makes Steam-DRM games like Skyrim exit at once. GameHub
    // games are started by GameHub. Both start the game's launcher exe, so a
    // script extender runs by taking the launcher's place (`launcher_swap`).
    let via_steam = bottle.is_steam_compat_prefix();
    let started_by_client = via_steam || bottle.source == crate::gamehub::SOURCE;
    let launcher_swap = if started_by_client {
        crate::launcher_swap::for_game(&game_id)
    } else {
        None
    };
    let mut extender_note: Option<String> = None;
    if started_by_client {
        match (use_skse, launcher_swap) {
            (true, Some(swap)) => {
                crate::launcher_swap::apply(&game_path, swap).map_err(|e| {
                    format!("Couldn't set up the script extender for a {} launch: {e}", bottle.source)
                })?;
            }
            // No launcher to swap (e.g. Starfield): Steam starts the game
            // exe itself, so a Steam launch option swaps in the loader.
            (true, None) if via_steam
                && crate::games::script_extender_loader(&game_id).is_some() =>
            {
                ensure_extender_launch_options(&game_id)?;
            }
            (true, None) => {
                return Err(format!(
                    "Script extenders aren't supported for this game under {} yet. \
                     Turn off the script extender option to start the game normally.",
                    bottle.source
                ));
            }
            (false, Some(swap)) => {
                crate::launcher_swap::restore(&game_path, swap)
                    .map_err(|e| format!("Couldn't restore {}: {e}", swap.launcher))?;
            }
            (false, None) if via_steam => {
                extender_note = clear_extender_launch_options(&game_id);
            }
            (false, None) => {}
        }
    }

    let mut launch_warnings: Vec<String> = Vec::new();

    // Detect game version once for the SKSE compat check and the version
    // guard below.
    let detected_version = if game_id == "skyrimse" {
        downgrader::detect_skyrim_version(&game_path).ok()
    } else {
        None
    };

    // Undo the retired SSE Engine Fixes for Wine integration. Runs BEFORE
    // the self-heal so stock Engine Fixes files that older versions withheld
    // (or renamed in staging) are restored here rather than reported as
    // "missing".
    if game_id == "skyrimse" {
        let t = Instant::now();
        let migration = skse::migrate_from_engine_fixes_wine(
            &db,
            &game_id,
            &bottle_name,
            &data_dir_check,
            &game_path,
        );
        log::info!("Pre-launch: Engine Fixes migration ({}ms)", t.elapsed().as_millis());
        launch_warnings.extend(migration.into_messages());
    }

    // Pre-launch self-heal: restore only managed files that went missing,
    // each resolved against its real deploy target, and tell the user.
    {
        let t = Instant::now();
        match deployer::restore_missing_files(
            &db, &game_id, &bottle_name, &data_dir_check, &game.game_path,
        ) {
            Ok(report) => {
                log::info!(
                    "Pre-launch: deployment integrity check ({} files, {} missing, {} restored, {}ms)",
                    report.checked,
                    report.missing,
                    report.restored.len(),
                    t.elapsed().as_millis()
                );
                if let Some(msg) = self_heal_warning(&report) {
                    log::warn!("Pre-launch: {}", msg);
                    launch_warnings.push(msg);
                }
            }
            Err(e) => {
                log::error!("Pre-launch: deployment integrity check failed: {}", e);
                launch_warnings.push(format!("Could not verify deployed mod files: {}", e));
            }
        }
    }

    // When SKSE is requested, it takes priority over custom executables.
    // Otherwise, check for a custom default executable first.
    if !use_skse && !started_by_client {
        let custom_exe =
            executables::get_default_executable(&db, &game_id, &bottle_name).unwrap_or(None);

        if let Some(custom) = custom_exe {
            let exe_path = PathBuf::from(&custom.exe_path);
            let work_dir = custom.working_dir.as_deref().map(Path::new);

            log::info!(
                "launch_game_cmd: using custom exe '{}' at {}",
                custom.name,
                exe_path.display()
            );

            return launcher::launch_game(&bottle, &exe_path, work_dir.or(Some(&game_path)), Some(&game_id), None)
                .map_err(|e| format!("Launch failed ({}): {}", bottle.source, e));
        }
    }

    // NOTE: Steam protocol launch (steam://rungameid/{id}) was attempted here
    // but doesn't work when Steam is installed on both macOS and in Wine —
    // the macOS Steam client intercepts the URL and shows "Invalid platform".
    // TODO: Investigate launching the steam:// URL inside Wine instead of on
    // the host OS, or find the Wine Steam.exe and pass launch args to it.

    // Determine which executable to launch.
    // 1. SKSE takes priority if requested
    // 2. Plugin's launch_executable() for games with launcher stubs (e.g. HL)
    // 3. Plugin's detected exe_path
    // 4. Fallback: search game root for executable name
    // Script-extender loader from the shared registry (games.rs) — covers
    // SKSE64/SKSE/F4SE/NVSE/FOSE/OBSE/SFSE, not just the Skyrim family.
    let script_extender_exe = games::script_extender_loader(&game_id);

    let exe_path = if use_skse && script_extender_exe.is_some() {
        let exe_name = script_extender_exe.unwrap();
        launcher::find_executable(&game_path, exe_name).ok_or_else(|| {
            format!(
                "Script extender loader '{}' not found in {}. Is it installed?",
                exe_name,
                game_path.display()
            )
        })?
    } else if let Some(launch_exe) = games::with_plugin(&game_id, |p| p.launch_executable(&game_path)).flatten() {
        // Plugin specifies a dedicated launch executable (e.g. HL root launcher
        // for DRM, vs the Phoenix binary used for detection)
        if launch_exe.exists() {
            launch_exe
        } else {
            return Err(format!(
                "Launch executable not found: {}",
                launch_exe.display()
            ));
        }
    } else {
        // Default: search for the first executable name from the plugin
        let exe_name = games::with_plugin(&game_id, |plugin| {
            plugin
                .executables()
                .first()
                .map(|s| s.to_string())
                .unwrap_or_default()
        })
        .unwrap_or_default();
        if exe_name.is_empty() {
            return Err(format!(
                "No executable configured for game '{}'. Cannot launch.",
                game_id
            ));
        }
        launcher::find_executable(&game_path, &exe_name).ok_or_else(|| {
            format!(
                "Game executable '{}' not found in {}",
                exe_name,
                game_path.display()
            )
        })?
    };

    log::info!(
        "launch_game_cmd: source={} bottle={} exe={} use_skse={}",
        bottle.source,
        bottle.name,
        exe_path.display(),
        use_skse
    );


    // Pre-launch SKSE compatibility check — warn on version mismatch
    let mut skse_warning: Option<String> = None;
    if use_skse && game_id == "skyrimse" {
        let skse_status = skse::detect_skse(&game_path);
        if let Some(ref downgrade_status) = detected_version {
            let compat = skse::check_skse_compatibility(&skse_status, downgrade_status);
            if !compat.compatible {
                log::warn!(
                    "SKSE compatibility issue: {} (SKSE={:?}, Game={})",
                    compat.message,
                    compat.skse_version,
                    compat.game_version
                );
                skse_warning = Some(compat.message);
            } else {
                log::info!(
                    "SKSE compatibility OK: SKSE={:?}, Game={}",
                    compat.skse_version,
                    compat.game_version
                );
            }
        }
    }

    // Pre-launch version guard — check active collection's target version
    if let Some(ref downgrade_status) = detected_version {
        let collections = db
            .list_installed_collections(&game_id, &bottle_name)
            .unwrap_or_default();
        let metadata_list = db
            .list_collection_metadata(&game_id, &bottle_name)
            .unwrap_or_default();

        let active_versions: Option<Vec<String>> = collections
            .iter()
            .find(|(_, _, enabled)| *enabled > 0)
            .and_then(|(name, _, _)| metadata_list.iter().find(|m| m.collection_name == *name))
            .and_then(|m| m.manifest_json.as_ref())
            .and_then(|json| serde_json::from_str::<serde_json::Value>(json).ok())
            .and_then(|v| v.get("gameVersions").cloned())
            .and_then(|v| serde_json::from_value::<Vec<String>>(v).ok());

        if let Some(target_versions) = active_versions {
            if !target_versions.is_empty() {
                let current = &downgrade_status.current_version;
                let is_se = current.starts_with("1.5.");
                let targets_se = target_versions.iter().any(|v| v.starts_with("1.5."));
                let targets_ae = target_versions.iter().any(|v| v.starts_with("1.6."));

                let mismatch =
                    (is_se && !targets_se && targets_ae) || (!is_se && targets_se && !targets_ae);

                if mismatch {
                    let target_label = if targets_se {
                        "SE (1.5.x)"
                    } else {
                        "AE (1.6.x)"
                    };
                    let current_label = if is_se { "SE" } else { "AE" };
                    let warning_msg = format!(
                        "Version mismatch: Active collection targets Skyrim {} but your game is {}. \
                         You may experience crashes or incompatible mods. \
                         Use Settings → Game Version to switch.",
                        target_label, current_label
                    );

                    skse_warning = Some(match skse_warning {
                        Some(existing) => format!("{} | {}", existing, warning_msg),
                        None => warning_msg,
                    });
                }
            }
        }
    }

    // Check if user has disabled automatic game launch fixes
    let fixes_disabled = config::get_config_value("disable_game_fixes")
        .unwrap_or(None)
        .map(|v| v == "true")
        .unwrap_or(false);

    // Pre-launch display fix for Skyrim SE: Wine input/registry fixes, and a
    // SkyrimPrefs.ini correction that keeps the user's display mode.
    if game_id == "skyrimse" && !fixes_disabled {
        match display_fix::auto_fix_display(&bottle, Some(&data_dir_check)) {
            Ok(result) => {
                if result.fixed {
                    log::info!(
                        "Auto-applied display fix: {}x{} fs={} borderless={} (was {}x{} fs={} borderless={})",
                        result.applied.width, result.applied.height,
                        result.applied.fullscreen, result.applied.borderless,
                        result.previous.width, result.previous.height,
                        result.previous.fullscreen, result.previous.borderless
                    );
                } else {
                    log::debug!("Display settings already correct, no fix needed");
                }
            }
            Err(e) => {
                log::warn!("Could not auto-fix display settings: {}", e);
            }
        }
    }

    // Deploy DXVK config on Linux (game-specific overrides for modded games)
    #[cfg(target_os = "linux")]
    {
        let t = Instant::now();
        if let Err(e) = crate::dxvk::deploy_config(
            &game_path,
            &game_id,
            &crate::dxvk::DxvkPreset::Default,
            &std::collections::HashMap::new(),
        ) {
            log::warn!("Failed to deploy DXVK config: {}", e);
        } else {
            log::info!("Pre-launch: DXVK config deployed ({}ms)", t.elapsed().as_millis());
        }
    }

    // Pre-launch plugin sync — ensure plugins.txt reflects all deployed
    // plugins as enabled.  This catches any staleness from the game itself
    // rewriting the file on a previous exit/crash.
    let t = Instant::now();
    if let Some(e) = crate::sync_plugins_logged(&game, &bottle, "pre-launch") {
        launch_warnings.push(format!(
            "plugins.txt could not be updated, so the game may start with a stale load order: {}",
            e
        ));
    }
    log::info!("Pre-launch: plugin sync ({}ms)", t.elapsed().as_millis());

    // Pre-launch SKSE plugin DLL version fix — swap incompatible plugins
    // for compatible alternatives from other installed mods' staging dirs.
    if game_id == "skyrimse" {
        let skyrim_prelaunch_start = Instant::now();
        let data_dir = PathBuf::from(&game.data_dir);
        let t = Instant::now();
        let skse_fixes = skse::fix_skse_plugin_conflicts(
            &db,
            &game_id,
            &bottle_name,
            &data_dir,
            &game_path,
        );
        log::info!("Pre-launch: SKSE plugin conflict fix ({} swapped, {}ms)", skse_fixes, t.elapsed().as_millis());

        // Disable Wine-incompatible SKSE plugins (CrashLogger, etc.)
        let t = Instant::now();
        let wine_disabled =
            skse::disable_wine_incompatible_plugins(&data_dir, &db, &game_id, &bottle_name);
        log::info!("Pre-launch: Wine-incompatible plugin check ({} disabled, {}ms)", wine_disabled.len(), t.elapsed().as_millis());
        if !wine_disabled.is_empty() {
            let names: Vec<&str> = wine_disabled.iter().map(|(n, _)| n.as_str()).collect();
            log::info!(
                "Pre-launch: disabled Wine-incompatible plugin(s): {}",
                names.join(", ")
            );
            let msg = format!(
                "Disabled Wine-incompatible plugin(s): {}. See Settings > Game > Wine-Incompatible Plugins to manage.",
                names.join(", ")
            );
            launch_warnings.push(msg);
        }
        log::info!("Pre-launch: Skyrim-specific fixes total: {}ms", skyrim_prelaunch_start.elapsed().as_millis());
    }

    log::info!("Pre-launch: total pre-launch pipeline: {}ms", launch_start.elapsed().as_millis());

    let mut result = if via_steam {
        launcher::launch_via_steam(&bottle)
    } else if started_by_client {
        // GameHub starts the game itself; with a script extender its launcher
        // entry now runs the loader, so hand GameHub the game's own exe.
        let game_exe = games::with_plugin(&game_id, |p| {
            p.executables().first().and_then(|n| launcher::find_executable(&game_path, n))
        })
        .flatten()
        .unwrap_or_else(|| exe_path.clone());
        launcher::launch_game(&bottle, &game_exe, Some(&game_path), Some(&game_id), None)
    } else {
        launcher::launch_game(&bottle, &exe_path, Some(&game_path), Some(&game_id), None)
    }
    .map_err(|e| format!("Launch failed ({}): {}", bottle.source, e))?;
    if let Some(note) = extender_note {
        result.warning = Some(match result.warning.take() {
            Some(w) => format!("{w}\n{note}"),
            None => note,
        });
    }
    if use_skse && launcher_swap.is_some() {
        let note = "The script extender starts in place of the game's launcher. \
                    If Steam verifies or updates the game, Corkscrew sets it up again on the next launch.";
        result.warning = Some(match result.warning.take() {
            Some(w) => format!("{w}\n{note}"),
            None => note.to_string(),
        });
    }

    // Cursor fix is now handled by Wine registry keys (set in auto_fix_display
    // above via fix_cursor_grab). No runtime Dock/Hot Corner/event tap needed.

    // Attach every pre-launch warning (SKSE/version compatibility first),
    // keeping any warning the launcher itself produced.
    if let Some(warning) = skse_warning {
        launch_warnings.insert(0, warning);
    }
    if !launch_warnings.is_empty() {
        let mut all: Vec<String> = result.warning.take().into_iter().collect();
        all.extend(launch_warnings);
        result.warning = Some(all.join("\n"));
    }

    // Register game lock so frontend can show "game is running" banner
    if result.success {
        if let Some(pid) = result.pid {
            game_locks.register(&game_id, &bottle_name, pid);
        }
    }

    Ok(result)
    }).await.map_err(crate::format_join_error)?
}

#[tauri::command]
pub async fn check_skse(game_id: String, bottle_name: String) -> Result<SkseStatus, String> {
    tokio::task::spawn_blocking(move || {
        if game_id != "skyrimse" {
            return Ok(SkseStatus {
                installed: false,
                loader_path: None,
                version: None,
                runtime: None,
                use_skse: false,
            });
        }

        let (_, game, _) = resolve_game(&game_id, &bottle_name)?;
        let game_path = PathBuf::from(&game.game_path);
        let mut status = skse::detect_skse(&game_path);
        status.use_skse = skse::get_skse_preference(&game_id, &bottle_name);

        Ok(status)
    })
    .await
    .map_err(crate::format_join_error)?
}

#[tauri::command]
pub fn get_skse_download_url() -> String {
    skse::skse_download_url().to_string()
}

#[tauri::command]
pub async fn install_skse_from_archive_cmd(
    game_id: String,
    bottle_name: String,
    archive_path: String,
) -> Result<SkseStatus, String> {
    tokio::task::spawn_blocking(move || {
        if game_id != "skyrimse" {
            return Err("SKSE is only available for Skyrim Special Edition".to_string());
        }

        let (_, game, _) = resolve_game(&game_id, &bottle_name)?;
        let game_path = PathBuf::from(&game.game_path);
        let archive = PathBuf::from(&archive_path);

        let mut status =
            skse::install_skse_from_archive(&game_path, &archive).map_err(|e| e.to_string())?;

        // Auto-enable SKSE after successful installation
        if status.installed {
            let _ = skse::set_skse_preference(&game_id, &bottle_name, true);
            status.use_skse = true;
        }

        Ok(status)
    })
    .await
    .map_err(crate::format_join_error)?
}

#[tauri::command]
pub async fn uninstall_skse_cmd(game_id: String, bottle_name: String) -> Result<SkseStatus, String> {
    tokio::task::spawn_blocking(move || {
        if game_id != "skyrimse" {
            return Err("SKSE is only available for Skyrim Special Edition".to_string());
        }

        let (_, game, _) = resolve_game(&game_id, &bottle_name)?;
        let game_path = PathBuf::from(&game.game_path);

        let mut status = skse::uninstall_skse(&game_path).map_err(|e| e.to_string())?;

        // Disable SKSE preference after uninstall
        if !status.installed {
            let _ = skse::set_skse_preference(&game_id, &bottle_name, false);
            status.use_skse = false;
        }

        Ok(status)
    })
    .await
    .map_err(crate::format_join_error)?
}

#[tauri::command]
pub async fn set_skse_preference_cmd(
    game_id: String,
    bottle_name: String,
    enabled: bool,
) -> Result<(), String> {
    tokio::task::spawn_blocking(move || {
        skse::set_skse_preference(&game_id, &bottle_name, enabled).map_err(|e| e.to_string())
    })
    .await
    .map_err(crate::format_join_error)?
}

#[tauri::command]
pub async fn check_skyrim_version(
    game_id: String,
    bottle_name: String,
) -> Result<DowngradeStatus, String> {
    tokio::task::spawn_blocking(move || {
        if game_id != "skyrimse" {
            return Err("Version check is only available for Skyrim SE".to_string());
        }

        let (_, game, _) = resolve_game(&game_id, &bottle_name)?;
        downgrader::detect_skyrim_version(Path::new(&game.game_path)).map_err(|e| e.to_string())
    })
    .await
    .map_err(crate::format_join_error)?
}

#[tauri::command]
pub async fn check_skse_compatibility_cmd(
    game_id: String,
    bottle_name: String,
) -> Result<skse::SkseCompatibility, String> {
    tokio::task::spawn_blocking(move || {
        if game_id != "skyrimse" {
            return Err("SKSE compatibility check is only for Skyrim SE".into());
        }

        let (_, game, _) = resolve_game(&game_id, &bottle_name)?;
        let game_path = PathBuf::from(&game.game_path);
        let skse_status = skse::detect_skse(&game_path);
        let downgrade_status =
            downgrader::detect_skyrim_version(&game_path).map_err(|e| e.to_string())?;

        Ok(skse::check_skse_compatibility(
            &skse_status,
            &downgrade_status,
        ))
    })
    .await
    .map_err(crate::format_join_error)?
}

#[tauri::command]
pub async fn get_skse_builds(
    game_id: String,
    bottle_name: String,
) -> Result<skse::SkseAvailableBuilds, String> {
    tokio::task::spawn_blocking(move || {
        if game_id != "skyrimse" {
            return Err("SKSE is only available for Skyrim Special Edition".into());
        }

        let (_, game, _) = resolve_game(&game_id, &bottle_name)?;
        let game_path = PathBuf::from(&game.game_path);
        let downgrade_status =
            downgrader::detect_skyrim_version(&game_path).map_err(|e| e.to_string())?;

        Ok(skse::get_available_skse_builds(
            &downgrade_status.current_version,
        ))
    })
    .await
    .map_err(crate::format_join_error)?
}

#[tauri::command]
pub async fn install_skse_auto_cmd(game_id: String, bottle_name: String) -> Result<SkseStatus, String> {
    if game_id != "skyrimse" {
        return Err("SKSE is only available for Skyrim Special Edition".into());
    }

    let (_, game, _) = resolve_game(&game_id, &bottle_name)?;
    let game_path = PathBuf::from(&game.game_path);
    let downgrade_status =
        downgrader::detect_skyrim_version(&game_path).map_err(|e| e.to_string())?;

    let mut status = skse::install_skse_auto(&game_path, &downgrade_status.current_version)
        .await
        .map_err(|e| e.to_string())?;

    if status.installed {
        let _ = skse::set_skse_preference(&game_id, &bottle_name, true);
        status.use_skse = true;
    }

    Ok(status)
}

#[tauri::command]
pub async fn scan_skse_plugins_cmd(
    game_id: String,
    bottle_name: String,
) -> Result<skse::SksePluginScanResult, String> {
    tokio::task::spawn_blocking(move || {
        if game_id != "skyrimse" {
            return Err("SKSE plugin scan is only available for Skyrim SE".into());
        }

        let (_, game, data_dir) = resolve_game(&game_id, &bottle_name)?;
        let game_path = PathBuf::from(&game.game_path);
        let version = downgrader::detect_skyrim_version(&game_path)
            .map(|s| s.current_version)
            .unwrap_or_else(|_| "unknown".to_string());

        let skse_version = skse::detect_skse(&game_path).version;
        Ok(skse::scan_skse_plugins(&data_dir, &version, skse_version.as_deref()))
    })
    .await
    .map_err(crate::format_join_error)?
}

#[tauri::command]
pub async fn fix_skse_plugins_cmd(
    game_id: String,
    bottle_name: String,
    state: State<'_, AppState>,
) -> Result<usize, String> {
    let db = state.db.clone();
    tokio::task::spawn_blocking(move || {
        let (_, game, data_dir) = resolve_game(&game_id, &bottle_name)?;
        let game_path = PathBuf::from(&game.game_path);
        Ok(skse::fix_skse_plugin_conflicts(
            &db,
            &game_id,
            &bottle_name,
            &data_dir,
            &game_path,
        ))
    })
    .await
    .map_err(crate::format_join_error)?
}

/// List SKSE plugins that have been auto-disabled for Wine compatibility.
#[tauri::command]
pub async fn list_disabled_wine_plugins_cmd(
    game_id: String,
    bottle_name: String,
) -> Result<Vec<(String, String)>, String> {
    tokio::task::spawn_blocking(move || {
        if game_id != "skyrimse" {
            return Ok(vec![]);
        }
        let (_, _, data_dir) = resolve_game(&game_id, &bottle_name)?;
        Ok(skse::list_disabled_wine_plugins(&data_dir))
    })
    .await
    .map_err(crate::format_join_error)?
}

/// Re-enable a Wine-incompatible plugin that was auto-disabled (user override).
#[tauri::command]
pub async fn reenable_wine_plugin_cmd(
    game_id: String,
    bottle_name: String,
    dll_name: String,
) -> Result<bool, String> {
    tokio::task::spawn_blocking(move || {
        if game_id != "skyrimse" {
            return Ok(false);
        }
        let (_, _, data_dir) = resolve_game(&game_id, &bottle_name)?;
        skse::reenable_wine_plugin(&data_dir, &dll_name)
    })
    .await
    .map_err(crate::format_join_error)?
}

#[tauri::command]
pub async fn fix_skyrim_display(bottle_name: String) -> Result<display_fix::DisplayFixResult, String> {
    tokio::task::spawn_blocking(move || {
        let bottle = resolve_bottle(&bottle_name)?;
        // Explicit user action: force exclusive fullscreen at native resolution.
        display_fix::force_exclusive_fullscreen(&bottle)
    })
    .await
    .map_err(crate::format_join_error)?
}

/// Version status of a Skyrim install relative to a downgrade target.
fn status_for_target(game_path: &Path, build: &downgrader::SkyrimBuild) -> Result<DowngradeStatus, String> {
    let mut status = downgrader::detect_skyrim_version(game_path).map_err(|e| e.to_string())?;
    status.target_version = build.version.to_string();
    status.is_downgraded =
        status.current_version.split_whitespace().next() == Some(build.version);
    Ok(status)
}

/// Apply a downloaded three-depot build to a Skyrim install, backing up
/// everything it replaces. See [`downgrader::apply_full_downgrade`].
fn apply_full_downgrade_for(
    bottle: &crate::bottles::Bottle,
    game_path: &Path,
    game_id: &str,
    build: &downgrader::SkyrimBuild,
) -> Result<DowngradeStatus, String> {
    let current = status_for_target(game_path, build)?;
    if current.is_downgraded {
        return Ok(current);
    }
    let depot_dirs = downgrader::full_depot_set_ready(&downgrader::depot_search_dirs(bottle), build)?;
    let aside = downgrader::content_catalog_candidates(game_path, &bottle.appdata_local());
    downgrader::apply_full_downgrade(
        game_path,
        &depot_dirs,
        &downgrader::new_full_downgrade_backup(game_path, game_id),
        &current.current_version,
        build.version,
        &aside,
    )
    .map_err(|e| e.to_string())?;
    status_for_target(game_path, build)
}

/// Downgrade Skyrim SE to `mode` (a known build such as "1.6.1170"; any
/// other value means 1.5.97). Every depot of the target build is applied, so
/// the exe, master files and BSAs match. Returns `NEEDS_DEPOT_DOWNLOAD` when
/// the depots haven't been downloaded yet.
#[tauri::command]
pub async fn downgrade_skyrim(
    game_id: String,
    bottle_name: String,
    mode: String,
) -> Result<DowngradeStatus, String> {
    if game_id != "skyrimse" {
        return Err("Downgrade is only available for Skyrim SE".to_string());
    }

    let (bottle, game, _) = resolve_game(&game_id, &bottle_name)?;
    let game_path = PathBuf::from(&game.game_path);
    let build = downgrader::downgrade_target(Some(&mode));

    let status = {
        let game_id = game_id.clone();
        let game_path = game_path.clone();
        tokio::task::spawn_blocking(move || -> Result<DowngradeStatus, String> {
            match apply_full_downgrade_for(&bottle, &game_path, &game_id, build) {
                Ok(status) => Ok(status),
                Err(reason) if reason.contains("hasn't been downloaded") => {
                    log::info!("Downgrade to {} needs a depot download: {}", build.version, reason);
                    Err("NEEDS_DEPOT_DOWNLOAD".to_string())
                }
                Err(reason) => Err(reason),
            }
        })
        .await
        .map_err(crate::format_join_error)??
    };

    // The new exe needs the matching SKSE build.
    if status.is_downgraded && skse::get_skse_preference(&game_id, &bottle_name) {
        match skse::install_skse_auto(&game_path, &status.current_version).await {
            Ok(skse_status) => log::info!(
                "Auto-reinstalled SKSE after downgrade: {:?}",
                skse_status.version
            ),
            Err(e) => log::warn!("SKSE auto-reinstall failed after downgrade: {}", e),
        }
    }

    Ok(status)
}

#[tauri::command]
pub async fn get_depot_download_command(
    game_id: String,
    bottle_name: String,
    target: Option<String>,
) -> Result<downgrader::DepotDownloadInfo, String> {
    tokio::task::spawn_blocking(move || {
        let (bottle, _, _) = resolve_game(&game_id, &bottle_name)?;
        downgrader::get_depot_download_info(&game_id, &bottle, target.as_deref())
            .map_err(|e| e.to_string())
    })
    .await
    .map_err(crate::format_join_error)?
}

#[tauri::command]
pub async fn start_depot_download(game_id: String, target: Option<String>) -> Result<bool, String> {
    tokio::task::spawn_blocking(move || {
        if game_id != "skyrimse" {
            return Err("Depot download only supported for Skyrim SE".into());
        }
        downgrader::send_depot_command_to_steam(target.as_deref())
    })
    .await
    .map_err(crate::format_join_error)?
}

/// The exe depot path once every depot of the target build is downloaded
/// and settled, else `None`.
#[tauri::command]
pub async fn check_depot_ready(
    game_id: String,
    bottle_name: String,
    target: Option<String>,
) -> Result<Option<String>, String> {
    tokio::task::spawn_blocking(move || {
        let (bottle, _, _) = resolve_game(&game_id, &bottle_name)?;
        let build = downgrader::downgrade_target(target.as_deref());
        match downgrader::full_depot_set_ready(&downgrader::depot_search_dirs(&bottle), build) {
            Ok(dirs) => Ok(dirs.last().map(|d| d.to_string_lossy().into_owned())),
            Err(reason) => {
                log::debug!("Depots for {} not ready: {}", build.version, reason);
                Ok(None)
            }
        }
    })
    .await
    .map_err(crate::format_join_error)?
}

#[tauri::command]
pub async fn apply_downgrade_cmd(
    game_id: String,
    bottle_name: String,
    target: Option<String>,
) -> Result<DowngradeStatus, String> {
    tokio::task::spawn_blocking(move || {
        let (bottle, game, _) = resolve_game(&game_id, &bottle_name)?;
        let build = downgrader::downgrade_target(target.as_deref());
        apply_full_downgrade_for(&bottle, Path::new(&game.game_path), &game_id, build)
    })
    .await
    .map_err(crate::format_join_error)?
}

/// Undo a full downgrade: put back every file it replaced.
#[tauri::command]
pub async fn restore_downgrade_cmd(
    game_id: String,
    bottle_name: String,
) -> Result<DowngradeStatus, String> {
    tokio::task::spawn_blocking(move || {
        let (_, game, _) = resolve_game(&game_id, &bottle_name)?;
        let game_path = PathBuf::from(&game.game_path);
        let backup = downgrader::full_downgrade_backup(&game_path, &game_id)
            .ok_or_else(|| "No downgrade backup exists for this install".to_string())?;
        downgrader::restore_full_downgrade(&backup).map_err(|e| e.to_string())?;
        downgrader::detect_skyrim_version(&game_path).map_err(|e| e.to_string())
    })
    .await
    .map_err(crate::format_join_error)?
}

#[tauri::command]
pub async fn list_game_versions(game_id: String) -> Result<Vec<downgrader::CachedVersion>, String> {
    tokio::task::spawn_blocking(move || Ok(downgrader::list_cached_versions(&game_id)))
        .await
        .map_err(crate::format_join_error)?
}

#[tauri::command]
pub async fn swap_game_version(
    game_id: String,
    bottle_name: String,
    target_version: String,
) -> Result<DowngradeStatus, String> {
    let (_, game, _) = resolve_game(&game_id, &bottle_name)?;
    let game_path = PathBuf::from(&game.game_path);

    // Cache current version before swapping
    if let Err(e) = downgrader::cache_current_version(&game_path, &game_id) {
        log::warn!("Failed to cache current version before swap: {}", e);
    }

    let status = downgrader::swap_to_version(&game_path, &game_id, &target_version)
        .map_err(|e| e.to_string())?;

    // Auto-reinstall SKSE for the new version if SKSE preference is enabled
    if game_id == "skyrimse" && skse::get_skse_preference(&game_id, &bottle_name) {
        match skse::install_skse_auto(&game_path, &target_version).await {
            Ok(skse_status) => {
                log::info!(
                    "Auto-reinstalled SKSE for version {}: {:?}",
                    target_version,
                    skse_status.version
                );
            }
            Err(e) => {
                log::warn!("SKSE auto-reinstall failed after version swap: {}", e);
            }
        }
    }

    Ok(status)
}

#[tauri::command]
pub fn set_vibrancy(window: tauri::Window, material: String) -> Result<(), String> {
    #[cfg(target_os = "macos")]
    {
        use window_vibrancy::{apply_vibrancy, NSVisualEffectMaterial, NSVisualEffectState};
        let mat = match material.as_str() {
            "sidebar" => NSVisualEffectMaterial::Sidebar,
            "underWindowBackground" => NSVisualEffectMaterial::UnderWindowBackground,
            "contentBackground" => NSVisualEffectMaterial::ContentBackground,
            "hudWindow" => NSVisualEffectMaterial::HudWindow,
            _ => NSVisualEffectMaterial::UnderWindowBackground,
        };
        apply_vibrancy(
            &window,
            mat,
            Some(NSVisualEffectState::FollowsWindowActiveState),
            None,
        )
        .map_err(|e| e.to_string())?;
    }
    #[cfg(not(target_os = "macos"))]
    {
        let _ = (window, material);
    }
    Ok(())
}


// --- Notes & Tags ---

#[tauri::command]
pub async fn set_mod_notes(
    mod_id: i64,
    notes: Option<String>,
    state: State<'_, AppState>,
) -> Result<(), String> {
    let db = state.db.clone();
    tokio::task::spawn_blocking(move || {
        db.set_user_notes(mod_id, notes.as_deref())
            .map_err(|e| e.to_string())
    })
    .await
    .map_err(crate::format_join_error)?
}

#[tauri::command]
pub async fn set_mod_source(
    mod_id: i64,
    source_type: String,
    source_url: Option<String>,
    state: State<'_, AppState>,
) -> Result<(), String> {
    let db = state.db.clone();
    tokio::task::spawn_blocking(move || {
        db.set_mod_source(mod_id, &source_type, source_url.as_deref())
            .map_err(|e| e.to_string())
    })
    .await
    .map_err(crate::format_join_error)?
}

#[tauri::command]
pub async fn set_mod_tags(
    mod_id: i64,
    tags: Vec<String>,
    state: State<'_, AppState>,
) -> Result<(), String> {
    let db = state.db.clone();
    tokio::task::spawn_blocking(move || db.set_user_tags(mod_id, &tags).map_err(|e| e.to_string()))
        .await
        .map_err(crate::format_join_error)?
}

#[tauri::command]
pub async fn get_all_tags(
    game_id: String,
    bottle_name: String,
    state: State<'_, AppState>,
) -> Result<Vec<String>, String> {
    let db = state.db.clone();
    tokio::task::spawn_blocking(move || {
        db.get_all_user_tags(&game_id, &bottle_name)
            .map_err(|e| e.to_string())
    })
    .await
    .map_err(crate::format_join_error)?
}


// --- Auto-category ---

#[tauri::command]
pub async fn backfill_categories(
    game_id: String,
    bottle_name: String,
    state: State<'_, AppState>,
) -> Result<usize, String> {
    let db = state.db.clone();
    tokio::task::spawn_blocking(move || {
        // Also backfill source_type for legacy mods with nexus_mod_id but source_type="manual"
        let _ = db.backfill_source_types(&game_id, &bottle_name);
        db.backfill_categories(&game_id, &bottle_name)
            .map_err(|e| e.to_string())
    })
    .await
    .map_err(crate::format_join_error)?
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn bulk_toggle_snapshot_preserves_deliberate_disables() {
        let tmp = tempfile::TempDir::new().unwrap();
        let db = crate::database::ModDatabase::new(&tmp.path().join("t.db")).unwrap();
        crate::rollback::init_schema(&db).unwrap();
        let ids: Vec<i64> = ["A", "B", "C", "D", "E"]
            .iter()
            .map(|n| {
                db.add_mod("skyrimse", "Gaming", None, n, "1.0", "x.zip", &[])
                    .unwrap()
            })
            .collect();

        // A is disabled on purpose before the bulk operation.
        db.set_enabled(ids[0], false).unwrap();

        // Bulk-disable A..E (what batch_toggle_mods does, after snapshotting).
        snapshot_before_bulk_toggle(&db, "skyrimse", "Gaming", ids.len(), false);
        for id in &ids {
            db.set_enabled(*id, false).unwrap();
        }

        let snaps = crate::rollback::list_snapshots(&db, "skyrimse", "Gaming").unwrap();
        assert_eq!(snaps.len(), 1, "bulk toggle must leave exactly one snapshot");
        assert!(snaps[0].name.contains("bulk disable of 5 mods"));

        crate::rollback::restore_snapshot(&db, snaps[0].id, "skyrimse", "Gaming").unwrap();
        let enabled = |id: i64| db.get_mod(id).unwrap().unwrap().enabled;
        assert!(!enabled(ids[0]), "deliberately disabled mod must stay disabled");
        for id in &ids[1..] {
            assert!(enabled(*id));
        }
    }

    #[test]
    fn self_heal_warning_summarises_restored_and_unrecoverable() {
        let quiet = deployer::SelfHealReport::default();
        assert!(self_heal_warning(&quiet).is_none());

        let report = deployer::SelfHealReport {
            checked: 10,
            missing: 5,
            restored: vec!["a.esp".into(), "b.esp".into(), "c.esp".into(), "d.esp".into()],
            unrecoverable: vec!["e.esp".into()],
            stale_dropped: 0,
        };
        let msg = self_heal_warning(&report).unwrap();
        assert!(msg.contains("Restored 4 missing mod files"), "{msg}");
        assert!(msg.contains("and 1 more"), "{msg}");
        assert!(msg.contains("1 managed mod file is missing"), "{msg}");
    }
}

