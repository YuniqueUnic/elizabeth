use crate::{Config, ConfigManager};
use ::merge::Merge;

#[test]
fn merging_two_yaml_configs_preserves_empty_strings_and_replaces_optional_blocks_and_lists() {
    let directory = tempfile::tempdir().unwrap();
    let load = |name: &str, yaml: &str| -> Config {
        let path = directory.path().join(name);
        std::fs::write(&path, yaml).unwrap();
        ConfigManager::new_with_file(path.to_str().unwrap())
            .load()
            .unwrap()
    };
    let mut base = load(
        "base.yaml",
        "app:
  server: {addr: file-address, port: 8976}
  storage: {s3: {bucket: base-bucket, region: local}}
  middleware: {cors: {allowed_origins: [https://example.invalid]}}
",
    );
    let overrides = load(
        "overrides.yaml",
        "app:
  server: {addr: '', port: 0}
  logging: {level: ' '}
  storage: {s3: {bucket: '', region: null}}
  room: {defaults: {role: ''}}
  middleware: {cors: {allowed_origins: []}, security: {enabled: false}}
",
    );

    let mut standalone = base.app.storage.s3.clone().unwrap();
    standalone.merge(overrides.app.storage.s3.clone().unwrap());
    assert_eq!(standalone.bucket, "base-bucket");
    assert_eq!(standalone.region, None);

    base.merge(overrides);
    assert_eq!(base.app.server.addr, "file-address");
    assert_eq!(base.app.server.port, 0);
    assert_eq!(base.app.logging.level, " ");
    assert_eq!(base.app.room.defaults.role, "");
    assert!(base.app.middleware.cors.allowed_origins.is_empty());
    assert!(!base.app.middleware.security.enabled);
    assert_eq!(base.app.storage.s3.as_ref().unwrap().bucket, "");

    base.merge(Config::default());
    assert!(base.app.storage.s3.is_none());
}
