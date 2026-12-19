//! Tests for persona parallelism propagation: a definition's `parallelism`
//! edit must reach the linked instance records the runtime actually reads.

use super::name_propagation_tests::agent;
use super::*;
use crate::managed_agents::{
    acp_agents_value,
    definition_home::EvidenceReadiness,
    device_home_migration::tests::{app, context, records, write},
    DEFAULT_AGENT_PARALLELISM,
};
use tauri::Manager;

fn instance(persona_id: &str, name: &str, parallelism: u32) -> ManagedAgentRecord {
    let mut record = agent(persona_id, name, Some(name));
    record.parallelism = parallelism;
    record
}

#[test]
fn instance_tracking_the_definition_receives_the_new_value() {
    let mut records = vec![instance("persona-1", "Paul", 10)];

    let updated = propagate_persona_parallelism(&mut records, "persona-1", Some(10), Some(32));

    assert_eq!(updated, vec!["pubkey-Paul".to_string()]);
    assert_eq!(records[0].parallelism, 32);
}

#[test]
fn minted_instance_exports_the_new_definition_value() {
    use crate::managed_agents::agent_snapshot::{build_snapshot, MemoryLevel};
    // Import and team snapshots mint instances with their own copy of the
    // definition value, which portable export reads first.
    let mut minted = instance("persona-1", "Paul", 10);
    minted.definition_parallelism = Some(10);
    let mut customised = instance("persona-1", "Birch", 4);
    customised.definition_parallelism = Some(10);
    let mut records = vec![minted, customised];

    propagate_persona_parallelism(&mut records, "persona-1", Some(10), Some(32));

    assert_eq!(records[0].definition_parallelism, Some(32));
    let exported = build_snapshot(&records[0], MemoryLevel::None, vec![], None);
    assert_eq!(
        exported.definition.parallelism,
        Some(32),
        "export matches what the instance runs"
    );
    assert_eq!(
        records[1].definition_parallelism,
        Some(10),
        "a customised instance is not propagated"
    );
}

#[test]
fn missing_previous_value_means_the_default() {
    let mut records = vec![instance("persona-1", "Paul", DEFAULT_AGENT_PARALLELISM)];

    let updated = propagate_persona_parallelism(&mut records, "persona-1", None, Some(32));

    assert_eq!(updated.len(), 1);
    assert_eq!(records[0].parallelism, 32);
}

#[test]
fn clearing_the_definition_value_propagates_the_default() {
    let mut records = vec![instance("persona-1", "Paul", 32)];

    let updated = propagate_persona_parallelism(&mut records, "persona-1", Some(32), None);

    assert_eq!(updated.len(), 1);
    assert_eq!(records[0].parallelism, DEFAULT_AGENT_PARALLELISM);
}

#[test]
fn customised_instance_keeps_its_own_value() {
    let mut records = vec![instance("persona-1", "Birch", 4)];

    let updated = propagate_persona_parallelism(&mut records, "persona-1", Some(10), Some(32));

    assert!(updated.is_empty());
    assert_eq!(records[0].parallelism, 4);
}

#[test]
fn instance_of_another_persona_is_untouched() {
    let mut records = vec![
        instance("persona-1", "Paul", 10),
        instance("persona-2", "Paul2", 10),
    ];

    propagate_persona_parallelism(&mut records, "persona-1", Some(10), Some(32));

    assert_eq!(records[0].parallelism, 32);
    assert_eq!(records[1].parallelism, 10, "other persona's instance");
}

#[test]
fn unchanged_definition_value_updates_nothing() {
    let mut records = vec![instance("persona-1", "Paul", 10)];

    let updated = propagate_persona_parallelism(&mut records, "persona-1", None, Some(10));

    assert!(
        updated.is_empty(),
        "None and the default are the same value"
    );
    assert_eq!(records[0].parallelism, 10);
}

#[test]
fn propagated_value_reaches_the_spawn_environment() {
    let mut records = vec![instance("persona-1", "Paul", 10)];

    propagate_persona_parallelism(&mut records, "persona-1", Some(10), Some(32));

    assert_eq!(acp_agents_value("codex-acp", records[0].parallelism), "32");
}

/// Drives the real `update_persona` transaction: the persona card's save must
/// rewrite the linked instance's stored parallelism, not only the definition.
#[test]
fn persona_edit_rewrites_linked_instances_in_the_store() {
    let dir = tempfile::tempdir().unwrap();
    let app = app(dir.path());
    let state = app.state::<AppState>();
    let (mut raw, _) = records();
    raw[0].share_across_devices = Some(true);
    raw[0].definition_parallelism = Some(10);
    raw[1].parallelism = 10;
    let mut customised = raw[1].clone();
    customised.pubkey = nostr::Keys::generate().public_key().to_hex();
    customised.parallelism = 4;
    raw.push(customised);
    let base = crate::managed_agents::managed_agents_base_dir(app.handle()).unwrap();
    write(&base, &raw);
    let tracking = raw[1].pubkey.clone();
    let custom = raw[2].pubkey.clone();

    let input: UpdatePersonaRequest = serde_json::from_value(serde_json::json!({
        "id": "one",
        "displayName": "One",
        "systemPrompt": "Test",
        "namePool": [],
        "behavior": { "parallelism": 32 },
    }))
    .unwrap();
    let (persona, _, profiles) = update_persona_locked_with(
        input,
        app.handle(),
        &state,
        |_, _, _| Ok(()),
        |_, _| Ok(context(EvidenceReadiness::Ready)),
        |_| Ok(Some(nostr::Keys::generate())),
        |_, _, _| {},
        || {},
        |_| Ok(()),
    )
    .unwrap();

    assert_eq!(persona.parallelism, Some(32));
    assert!(profiles.is_empty(), "no profile change, no kind:0 sync");
    let after = crate::managed_agents::persona_device_view::read_policy_records(
        &base.join("managed-agents.json"),
    )
    .unwrap();
    let find = |pubkey: &str| after.iter().find(|r| r.pubkey == pubkey).unwrap();
    assert_eq!(find(&tracking).parallelism, 32, "tracking instance");
    assert_eq!(find(&custom).parallelism, 4, "customised instance");
}

/// A seeded store: persona `one` at parallelism 10 with one instance that
/// tracks it and one the user customised.
struct Seeded {
    _dir: tempfile::TempDir,
    app: tauri::App<tauri::test::MockRuntime>,
    store: std::path::PathBuf,
    tracking: String,
    custom: String,
}

fn seeded_store() -> Seeded {
    let dir = tempfile::tempdir().unwrap();
    let app = app(dir.path());
    let (mut raw, _) = records();
    raw[0].share_across_devices = Some(true);
    raw[0].definition_parallelism = Some(10);
    raw[1].parallelism = 10;
    let mut customised = raw[1].clone();
    customised.pubkey = nostr::Keys::generate().public_key().to_hex();
    customised.parallelism = 4;
    raw.push(customised);
    let base = crate::managed_agents::managed_agents_base_dir(app.handle()).unwrap();
    write(&base, &raw);
    Seeded {
        store: base.join("managed-agents.json"),
        tracking: raw[1].pubkey.clone(),
        custom: raw[2].pubkey.clone(),
        _dir: dir,
        app,
    }
}

fn save_parallelism_32(
    seeded: &Seeded,
    retain: impl FnOnce(
        &tauri::AppHandle<tauri::test::MockRuntime>,
        &AppState,
        &AgentDefinition,
    ) -> Result<(), String>,
) -> Result<(), String> {
    let state = seeded.app.state::<AppState>();
    let input: UpdatePersonaRequest = serde_json::from_value(serde_json::json!({
        "id": "one",
        "displayName": "One",
        "systemPrompt": "Test",
        "namePool": [],
        "behavior": { "parallelism": 32 },
    }))
    .unwrap();
    update_persona_locked_with(
        input,
        seeded.app.handle(),
        &state,
        retain,
        |_, _| Ok(context(EvidenceReadiness::Ready)),
        |_| Ok(Some(nostr::Keys::generate())),
        |_, _, _| {},
        || {},
        |_| Ok(()),
    )
    .map(|_| ())
}

/// The persona definition's parallelism and each instance's, as stored.
fn stored_parallelism(seeded: &Seeded) -> (Option<u32>, u32, u32) {
    let after =
        crate::managed_agents::persona_device_view::read_policy_records(&seeded.store).unwrap();
    let find = |pubkey: &str| after.iter().find(|r| r.pubkey == pubkey).unwrap();
    let definition = after
        .iter()
        .find(|r| r.pubkey.is_empty() && r.slug.as_deref() == Some("one"))
        .unwrap();
    (
        definition.to_definition_view().unwrap().parallelism,
        find(&seeded.tracking).parallelism,
        find(&seeded.custom).parallelism,
    )
}

/// A failure after the save must not leave the definition at 32 with the
/// instances still at 10: the next save would see the definition already at 32
/// and skip the propagation for good.
#[test]
fn failure_after_the_save_does_not_split_definition_and_instances() {
    let seeded = seeded_store();

    let failed = save_parallelism_32(&seeded, |_, _, _| Err("retain failed".into()));

    assert_eq!(failed.unwrap_err(), "retain failed");
    assert_eq!(
        stored_parallelism(&seeded),
        (Some(32), 32, 4),
        "definition and tracking instance move together; customised one stays"
    );
    save_parallelism_32(&seeded, |_, _, _| Ok(())).unwrap();
    assert_eq!(
        stored_parallelism(&seeded),
        (Some(32), 32, 4),
        "retry is stable"
    );
}

/// A failed write leaves the old snapshot whole, and the retry propagates.
#[cfg(unix)]
#[test]
fn failed_write_keeps_the_old_snapshot_and_the_retry_propagates() {
    use std::os::unix::fs::PermissionsExt;
    let seeded = seeded_store();
    let directory = seeded.store.parent().unwrap().to_path_buf();
    let writable = std::fs::metadata(&directory).unwrap().permissions();
    std::fs::set_permissions(&directory, std::fs::Permissions::from_mode(0o500)).unwrap();
    // Root ignores directory permissions, so the injection would not bite.
    let injected = std::fs::File::create(directory.join(".probe")).is_err();

    let failed = save_parallelism_32(&seeded, |_, _, _| Ok(()));
    std::fs::set_permissions(&directory, writable).unwrap();
    if !injected {
        return;
    }

    assert!(failed.is_err(), "the store write must fail");
    assert_eq!(
        stored_parallelism(&seeded),
        (Some(10), 10, 4),
        "neither definition nor instances changed"
    );
    save_parallelism_32(&seeded, |_, _, _| Ok(())).unwrap();
    assert_eq!(
        stored_parallelism(&seeded),
        (Some(32), 32, 4),
        "the retry propagates"
    );
}
