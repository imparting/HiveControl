use hive_service::config::{AgentConfigFile, DEFAULT_LISTEN};

#[test]
fn defaults_leave_the_agent_disabled() {
    let config = AgentConfigFile::default();
    assert!(!config.enabled);
    assert_eq!(config.listen, DEFAULT_LISTEN);
    assert!(config.password.is_empty());
    assert!(!config.name.is_empty());
}

#[test]
fn atomically_replaces_existing_config_without_leaving_a_temp_file() {
    let directory = std::env::temp_dir().join(format!(
        "hivecontrol-config-test-{}-{}",
        std::process::id(),
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos()
    ));
    let path = directory.join("agent.json");
    let first = AgentConfigFile {
        enabled: true,
        listen: "0.0.0.0:47810".into(),
        password: "first-pass".into(),
        name: "DESK-A".into(),
    };
    let second = AgentConfigFile {
        enabled: false,
        listen: "127.0.0.1:47810".into(),
        password: String::new(),
        name: "DESK-B".into(),
    };
    hive_service::config::write_config_to(&path, &first).unwrap();
    let stored = std::fs::read_to_string(&path).unwrap();
    assert!(
        !stored.contains("first-pass"),
        "the Agent password must not be stored as plaintext: {stored}"
    );
    hive_service::config::write_config_to(&path, &second).unwrap();
    assert_eq!(
        hive_service::config::read_config_from(&path).unwrap(),
        second
    );
    let entries: Vec<_> = std::fs::read_dir(&directory)
        .unwrap()
        .map(|entry| entry.unwrap().file_name())
        .collect();
    assert_eq!(entries, vec![std::ffi::OsString::from("agent.json")]);
    std::fs::remove_dir_all(directory).unwrap();
}

#[test]
fn enabled_config_allows_an_empty_password_only_on_loopback() {
    let loopback = AgentConfigFile {
        enabled: true,
        listen: "127.0.0.1:47810".into(),
        password: String::new(),
        name: "LOOPBACK".into(),
    };
    assert!(hive_service::config::validate_config(&loopback).is_ok());

    let wildcard = AgentConfigFile {
        enabled: true,
        listen: DEFAULT_LISTEN.into(),
        password: String::new(),
        name: "WILDCARD".into(),
    };
    assert!(
        hive_service::config::validate_config(&wildcard).is_err(),
        "an enabled all-interfaces Agent must require a password"
    );

    let disabled = AgentConfigFile {
        enabled: false,
        listen: DEFAULT_LISTEN.into(),
        password: String::new(),
        name: "DISABLED".into(),
    };
    assert!(hive_service::config::validate_config(&disabled).is_ok());

    let invalid_listen = AgentConfigFile {
        enabled: false,
        listen: " ".into(),
        password: String::new(),
        name: "BAD-LISTEN".into(),
    };
    assert!(hive_service::config::validate_config(&invalid_listen).is_err());
}
