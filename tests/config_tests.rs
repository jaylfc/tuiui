use tuiui::config::Config;

#[test]
fn defaults_are_sane() {
    let c = Config::default();
    assert!(c.snapping_enabled);
    assert_eq!(c.snap_threshold, 3);
    // No apps auto-start by default; the desktop seeds Files + Store pins instead.
    assert!(c.apps.is_empty());
    assert_eq!(c.desktop_pins.len(), 2);
}

#[test]
fn parses_toml_overrides() {
    let toml = r#"
snapping_enabled = false
snap_threshold = 5
[[apps]]
name = "shell"
command = "bash"
"#;
    let c = Config::from_toml_str(toml).unwrap();
    assert!(!c.snapping_enabled);
    assert_eq!(c.snap_threshold, 5);
    assert_eq!(c.apps.len(), 1);
    assert_eq!(c.apps[0].command, "bash");
}

#[test]
fn save_and_load_roundtrip() {
    let dir = std::env::temp_dir().join(format!("tuiui-cfg-{}", std::process::id()));
    std::env::set_var("XDG_CONFIG_HOME", &dir);
    let c = Config {
        snapping_enabled: false,
        window_shadows: false,
        snap_threshold: 7,
        ..Config::default()
    };
    c.save().unwrap();
    let loaded = Config::load();
    assert!(!loaded.snapping_enabled);
    assert!(!loaded.window_shadows);
    assert_eq!(loaded.snap_threshold, 7);
    std::env::remove_var("XDG_CONFIG_HOME");
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn config_defaults_grid_2x2() {
    let c = Config::default();
    assert_eq!(c.grid_rows, 2);
    assert_eq!(c.grid_cols, 2);
    assert_eq!(c.tile_gap, 0);
    assert!(!c.auto_tile);
}

#[test]
fn default_apps_has_builtin_image_handler() {
    let c = Config::default();
    assert_eq!(c.default_apps.get("image").map(String::as_str), Some("@image"));
    assert_eq!(c.default_apps.get("directory").map(String::as_str), Some("@navigate"));
}

#[test]
fn desktop_defaults_have_files_and_store_pins() {
    let c = Config::default();
    assert!(c.desktop_enabled);
    let cmds: Vec<&str> = c.desktop_pins.iter().map(|p| p.command.as_str()).collect();
    assert!(cmds.contains(&"@files"));
    assert!(cmds.contains(&"@store"));
    assert!(c.desktop_positions.is_empty());
}

#[test]
fn headless_size_defaults_to_200x50() {
    assert_eq!(Config::default().headless_size(), (200, 50));
    let c = Config::from_toml_str("snap_threshold = 4").unwrap();
    assert_eq!(c.headless_size(), (200, 50));
}

#[test]
fn headless_size_parses_valid_value() {
    let c = Config::from_toml_str("headless_size = \"180x60\"").unwrap();
    assert_eq!(c.headless_size(), (180, 60));
    let c = Config::from_toml_str("headless_size = \"40x10\"").unwrap();
    assert_eq!(c.headless_size(), (40, 10));
    let c = Config::from_toml_str("headless_size = \"1000x500\"").unwrap();
    assert_eq!(c.headless_size(), (1000, 500));
}

#[test]
fn headless_size_out_of_range_or_garbage_falls_back() {
    for bad in ["39x50", "1001x50", "200x9", "200x501", "0x0", "abc", "200", "200x", "x50", "-5x50", "200x50x1"] {
        let c = Config::from_toml_str(&format!("headless_size = \"{bad}\"")).unwrap();
        assert_eq!(c.headless_size(), (200, 50), "{bad:?} must fall back");
    }
}

#[test]
fn parse_size_is_strict() {
    use tuiui::config::parse_size;
    assert_eq!(parse_size("120x40"), Some((120, 40)));
    assert_eq!(parse_size("10x5"), None);
    assert_eq!(parse_size(" 120x40"), None);
}
