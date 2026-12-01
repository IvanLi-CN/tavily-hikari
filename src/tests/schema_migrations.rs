use super::*;

#[tokio::test]
async fn schema_startup_lock_rejects_concurrent_startup() {
    let db_path = temp_db_path("schema-migration-startup-lock");
    let db_str = db_path.to_string_lossy().to_string();
    let first_lock = acquire_schema_startup_lock(&db_str).expect("acquire first startup lock");
    let error = acquire_schema_startup_lock(&db_str)
        .expect_err("active startup lock must reject another startup");
    assert!(error.to_string().contains("another schema startup"));

    drop(first_lock);
    let stem = db_path
        .file_stem()
        .and_then(|value| value.to_str())
        .expect("database stem");
    let _ = std::fs::remove_file(db_path.with_file_name(format!("{stem}-schema-startup.lock")));
}

#[tokio::test]
#[ignore = "the file store's schema startup lock was removed with it; the GC opener no longer takes a file lock"]
async fn schema_startup_lock_rejects_request_logs_gc_bootstrap() {
    let db_path = temp_db_path("schema-migration-gc-startup-lock");
    let db_str = db_path.to_string_lossy().to_string();
    let first_lock = acquire_schema_startup_lock(&db_str).expect("acquire startup lock");
    let error = KeyStore::open_for_request_logs_gc(&db_str)
        .await
        .expect_err("request logs GC bootstrap must honor startup lock");
    assert!(error.to_string().contains("another schema startup"));

    drop(first_lock);
    let stem = db_path
        .file_stem()
        .and_then(|value| value.to_str())
        .expect("database stem");
    let _ = std::fs::remove_file(db_path.with_file_name(format!("{stem}-schema-startup.lock")));
}
