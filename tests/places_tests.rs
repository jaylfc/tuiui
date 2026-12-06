use tuiui::config::Config;

#[test]
fn places_keys_parse_into_vectors() {
    let cfg: Config = toml::from_str(
        r#"
places_command = ["taos", "term", "places", "--json"]
remote_launch = ["taos", "term", "open", "--place", "{place}", "--"]
"#,
    )
    .unwrap();
    assert_eq!(
        cfg.places_command,
        Some(vec!["taos".into(), "term".into(), "places".into(), "--json".into()])
    );
    assert_eq!(cfg.remote_launch.as_ref().unwrap().len(), 6);
    assert_eq!(cfg.remote_launch.unwrap()[4], "{place}");
}

#[test]
fn places_keys_default_to_none() {
    let cfg: Config = toml::from_str("").unwrap();
    assert_eq!(cfg.places_command, None);
    assert_eq!(cfg.remote_launch, None);
    let cfg = Config::default();
    assert!(cfg.places_command.is_none() && cfg.remote_launch.is_none());
}
