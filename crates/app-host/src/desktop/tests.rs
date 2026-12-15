use std::fs;
use std::path::{Path, PathBuf};

use super::*;
use mera_app_host_tests_helper::*;

mod mera_app_host_tests_helper {
    use super::*;

    pub(super) fn write_file(path: &Path) {
        fs::write(path, b"#!/bin/sh\n").expect("write fixture");
    }
}

#[test]
fn an_existing_env_path_wins_over_the_sibling() {
    let dir = tempfile::tempdir().expect("temp dir");
    let explicit = dir.path().join("custom-mod");
    write_file(&explicit);
    let sibling = dir
        .path()
        .join(format!("{TEXT_MOD_NAME}{}", std::env::consts::EXE_SUFFIX));
    write_file(&sibling);

    assert_eq!(
        text_mod_candidate(Some(explicit.as_os_str()), Some(dir.path())),
        Some(explicit)
    );
}

#[test]
fn a_missing_env_path_falls_back_to_the_sibling() {
    let dir = tempfile::tempdir().expect("temp dir");
    let sibling = dir
        .path()
        .join(format!("{TEXT_MOD_NAME}{}", std::env::consts::EXE_SUFFIX));
    write_file(&sibling);

    assert_eq!(
        text_mod_candidate(
            Some(dir.path().join("missing").as_os_str()),
            Some(dir.path())
        ),
        Some(sibling)
    );
}

#[test]
fn without_an_env_path_only_an_existing_sibling_is_used() {
    let dir = tempfile::tempdir().expect("temp dir");
    assert_eq!(text_mod_candidate(None, Some(dir.path())), None);

    let sibling = dir
        .path()
        .join(format!("{TEXT_MOD_NAME}{}", std::env::consts::EXE_SUFFIX));
    write_file(&sibling);
    assert_eq!(
        text_mod_candidate(None, Some(dir.path())),
        Some(sibling.clone())
    );
    assert_eq!(text_mod_candidate(None, None), None);
}

#[test]
fn resolve_app_data_dir_keeps_default_when_unset() {
    let default_dir = PathBuf::from("/tmp/default-app-data");
    assert_eq!(
        resolve_app_data_dir(None, default_dir.clone()),
        Ok(default_dir)
    );
}

#[test]
fn resolve_app_data_dir_uses_absolute_override() {
    let default_dir = PathBuf::from("/tmp/default-app-data");
    let override_dir = std::env::temp_dir().join("mera-e2e-app-data");
    assert_eq!(
        resolve_app_data_dir(Some(override_dir.as_os_str()), default_dir),
        Ok(override_dir)
    );
}

#[test]
fn resolve_app_data_dir_rejects_empty_and_relative_paths() {
    let default_dir = PathBuf::from("/tmp/default-app-data");
    let empty_err = resolve_app_data_dir(Some(std::ffi::OsStr::new("")), default_dir.clone())
        .expect_err("empty override should fail");
    assert!(empty_err.contains(APP_DATA_DIR_ENV));

    let rel_err = resolve_app_data_dir(Some(std::ffi::OsStr::new("relative/dir")), default_dir)
        .expect_err("relative override should fail");
    assert!(rel_err.contains(APP_DATA_DIR_ENV));
}

#[test]
fn resolve_mods_dir_uses_explicit_override_even_when_app_data_env_is_set() {
    let temp = tempfile::tempdir().expect("temp dir");
    let app_data = temp.path().join("app-data");
    let home = temp.path().join("home");
    let exe_dir = temp.path().join("install");
    let local_data = temp.path().join("local-data");
    let explicit = temp.path().join("custom-mods");

    let (resolved, warning) = resolve_mods_dir(
        Some(explicit.as_os_str()),
        true,
        &app_data,
        Some(&home),
        Some(&exe_dir),
        Some(&local_data),
    )
    .expect("explicit MERA_MODS_DIR should succeed");
    assert_eq!(resolved, explicit);
    assert!(warning.is_none());
}

#[test]
fn resolve_mods_dir_rejects_empty_and_relative_paths() {
    let temp = tempfile::tempdir().expect("temp dir");
    let app_data = temp.path().join("app-data");

    let empty_err = resolve_mods_dir(
        Some(std::ffi::OsStr::new("")),
        false,
        &app_data,
        None,
        None,
        None,
    )
    .expect_err("empty MERA_MODS_DIR must fail");
    assert!(empty_err.contains(MODS_DIR_ENV));

    let rel_err = resolve_mods_dir(
        Some(std::ffi::OsStr::new("relative/mods")),
        false,
        &app_data,
        None,
        None,
        None,
    )
    .expect_err("relative MERA_MODS_DIR must fail");
    assert!(rel_err.contains(MODS_DIR_ENV));
}

#[test]
fn resolve_mods_dir_isolates_under_app_data_dir_when_app_data_env_is_set() {
    let temp = tempfile::tempdir().expect("temp dir");
    let app_data = temp.path().join("app-data");
    let home = temp.path().join("home");
    let exe_dir = temp.path().join("install");
    let local_data = temp.path().join("local-data");

    let (resolved, warning) = resolve_mods_dir(
        None,
        true,
        &app_data,
        Some(&home),
        Some(&exe_dir),
        Some(&local_data),
    )
    .expect("MERA_APP_DATA_DIR isolation should succeed");
    assert_eq!(resolved, app_data.join("mods"));
    assert!(warning.is_none());
}

#[test]
fn resolve_mods_dir_uses_platform_default_when_env_unset() {
    let temp = tempfile::tempdir().expect("temp dir");
    let app_data = temp.path().join("app-data");
    let home = temp.path().join("home");
    let exe_dir = temp.path().join("install");
    let local_data = temp.path().join("local-data");
    fs::create_dir_all(&exe_dir).expect("create exe dir");

    let (resolved, warning) = resolve_mods_dir(
        None,
        false,
        &app_data,
        Some(&home),
        Some(&exe_dir),
        Some(&local_data),
    )
    .expect("platform default should succeed");
    #[cfg(unix)]
    assert_eq!(resolved, home.join(".mera").join("mods"));
    #[cfg(windows)]
    assert_eq!(resolved, exe_dir.join("mods"));
    assert!(warning.is_none());
}

#[test]
fn resolve_default_app_data_dir_matches_platform_convention() {
    let temp = tempfile::tempdir().expect("temp dir");
    let home = temp.path().join("home");
    let xdg = temp.path().join("xdg");
    let roaming = temp.path().join("roaming");
    let local = temp.path().join("local");

    let resolved =
        resolve_default_app_data_dir(Some(&home), Some(&xdg), Some(&roaming), Some(&local))
            .expect("default app data dir resolves");

    #[cfg(target_os = "macos")]
    assert_eq!(
        resolved,
        home.join("Library")
            .join("Application Support")
            .join(APP_IDENTIFIER)
    );
    #[cfg(target_os = "windows")]
    assert_eq!(resolved, roaming.join(APP_IDENTIFIER));
    #[cfg(not(any(target_os = "macos", target_os = "windows")))]
    assert_eq!(resolved, xdg.join(APP_IDENTIFIER));
}

#[tokio::test]
async fn desktop_host_subscribe_events_and_active_project_shared_across_clones() {
    let temp = tempfile::tempdir().expect("temp dir");
    let host = DesktopHost::bootstrap(temp.path())
        .await
        .expect("bootstrap desktop host");
    let cloned = host.clone();

    assert_eq!(host.active_project_id().as_str(), "default");
    assert_eq!(
        host.workspace_arc().workspace_scope().as_str(),
        WORKSPACE_SCOPE
    );

    host.create_project(
        "proj-2".to_owned(),
        ProjectMetadataInputDto {
            name: "Project 2".to_owned(),
            description: "Second project".to_owned(),
            created_at: None,
            updated_at: None,
        },
    )
    .await
    .expect("create proj-2");

    host.set_active_project("proj-2")
        .await
        .expect("switch active project");
    assert_eq!(cloned.active_project_id().as_str(), "proj-2");

    let mut rx = host.subscribe_events();
    let batch = serde_json::to_value(CommandBatch::new(
        mera_core::model::CommandBatchId::new("batch-1"),
        OperationContext::new(
            CommandActor::new(CommandActorKind::Human),
            CommandProvenance::Direct,
        ),
        mera_core::model::DocumentVersion::new(0),
        mera_core::event::Timestamp::new("2026-12-15T00:00:00Z"),
        vec![BoardCommand::AddItem {
            item_id: mera_core::model::BoardItemId::new("note-1"),
            kind: mera_core::board::BoardItemKind::Note {
                content: "hello".to_owned(),
            },
            position: mera_core::board::BoardItemPosition::new(10, 20),
            size: mera_core::board::BoardItemSize::new(200, 100),
        }],
    ))
    .expect("serialize board command batch");
    host.apply_board_commands("proj-2", batch)
        .await
        .expect("apply board command");

    let event = rx.recv().await.expect("receive board.changed event");
    assert!(matches!(
        event,
        Event::Document {
            ref kind,
            ref project_id,
            ..
        } if kind == "board.changed" && project_id == "proj-2"
    ));

    host.delete_project("proj-2").await.expect("delete proj-2");
    assert_eq!(cloned.active_project_id().as_str(), "default");

    host.shutdown().await;
}
