use codex_bridge_lib::config::read_current;
use codex_bridge_lib::migration::{ImportMode, export_bundle, import_bundle};
use rusqlite::Connection;
use std::fs;
use std::path::Path;

#[test]
fn lightweight_merge_preserves_target_tasks_and_adds_memory() {
    let temp = tempfile::tempdir().unwrap();
    let source = temp.path().join("source");
    let target = temp.path().join("target");
    let bundle = temp.path().join("transfer.codexbridge");
    create_home(&source, "source", "source-thread");
    create_home(&target, "target", "target-thread");
    let source_profile = read_current(&source).unwrap();
    let target_profile = read_current(&target).unwrap();

    export_bundle(&source, &bundle, &source_profile, |_| {}).unwrap();
    import_bundle(&bundle, &target, ImportMode::Merge, &target_profile, |_| {}).unwrap();

    assert!(!target.join("sessions/source-thread.jsonl").exists());
    let session = fs::read_to_string(target.join("sessions/target-thread.jsonl")).unwrap();
    assert!(session.contains(r#""model_provider":"target""#));
    assert_eq!(
        fs::read_to_string(target.join("memories/source.md")).unwrap(),
        "memory from source"
    );
    let state = Connection::open(target.join("state_5.sqlite")).unwrap();
    let provider: String = state
        .query_row(
            "SELECT model_provider FROM threads WHERE id='target-thread'",
            [],
            |row| row.get(0),
        )
        .unwrap();
    assert_eq!(provider, "target");
    assert_eq!(read_current(&target).unwrap(), target_profile);
}

fn create_home(home: &Path, provider: &str, thread: &str) {
    fs::create_dir_all(home.join("sessions")).unwrap();
    fs::create_dir_all(home.join("memories")).unwrap();
    fs::write(
        home.join("auth.json"),
        format!(r#"{{"OPENAI_API_KEY":"sk-{provider}"}}"#),
    )
    .unwrap();
    fs::write(
        home.join("config.toml"),
        format!(
            "model_provider = \"{provider}\"\n[model_providers.{provider}]\nname = \"{provider}\"\nbase_url = \"https://{provider}.test/v1\"\n"
        ),
    )
    .unwrap();
    fs::write(
        home.join("sessions").join(format!("{thread}.jsonl")),
        format!("{{\"payload\":{{\"model_provider\":\"{provider}\"}}}}\n"),
    )
    .unwrap();
    fs::write(
        home.join("memories").join(format!("{provider}.md")),
        format!("memory from {provider}"),
    )
    .unwrap();
    let state = Connection::open(home.join("state_5.sqlite")).unwrap();
    state
        .execute_batch("CREATE TABLE threads (id TEXT PRIMARY KEY, model_provider TEXT NOT NULL);")
        .unwrap();
    state
        .execute("INSERT INTO threads VALUES (?1, ?2)", (thread, provider))
        .unwrap();
}
