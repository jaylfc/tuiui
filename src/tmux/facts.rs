//! Values a format reads: name, index, id, and whether it is attached or dead.

/// Facts for one app: one session `$N`, one window `@N`, one pane `%N`.
/// Every field is one app's numbers and strings, as a tmux 3.5a format sees
/// them. An empty text is a known value and reads as `Some("")`; `None` is an
/// unknown name or a field that is not set.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Facts {
    // session
    pub session_name: String,
    pub session_id: String,
    pub session_windows: i64,
    pub session_created: i64,
    pub session_activity: i64,
    pub session_attached: i64,
    pub session_path: Option<String>,
    pub session_group: String,
    pub session_grouped: i64,
    pub session_alerts: String,
    // window
    pub window_id: String,
    pub window_index: i64,
    pub window_name: String,
    pub window_active: i64,
    pub window_width: i64,
    pub window_height: i64,
    pub window_panes: i64,
    pub window_activity: i64,
    pub window_zoomed_flag: i64,
    pub window_flags: String,
    pub window_raw_flags: String,
    pub window_last_flag: i64,
    pub window_bell_flag: i64,
    pub window_activity_flag: i64,
    pub window_silence_flag: i64,
    pub window_layout: Option<String>,
    // pane
    pub pane_id: String,
    pub pane_index: i64,
    pub pane_pid: Option<i64>,
    pub pane_tty: Option<String>,
    pub pane_title: String,
    pub pane_active: i64,
    pub pane_width: i64,
    pub pane_height: i64,
    pub pane_left: i64,
    pub pane_top: i64,
    pub pane_current_path: Option<String>,
    pub pane_current_command: Option<String>,
    pub pane_start_command: Option<String>,
    pub pane_start_path: Option<String>,
    pub pane_dead: i64,
    pub pane_dead_status: Option<i64>,
    pub pane_in_mode: i64,
    pub pane_mode: String,
    pub pane_pipe: i64,
    pub pane_marked: i64,
    pub pane_at_left: i64,
    pub pane_at_right: i64,
    pub pane_at_top: i64,
    pub pane_at_bottom: i64,
    // screen
    pub cursor_x: Option<i64>,
    pub cursor_y: Option<i64>,
    pub cursor_flag: Option<i64>,
    pub alternate_on: Option<i64>,
    pub history_size: Option<i64>,
    pub history_limit: Option<i64>,
    pub mouse_any_flag: Option<i64>,
    pub mouse_all_flag: Option<i64>,
    pub mouse_button_flag: Option<i64>,
    pub mouse_standard_flag: Option<i64>,
    pub mouse_sgr_flag: Option<i64>,
    // server
    pub version: String,
    pub pid: Option<i64>,
    pub start_time: Option<i64>,
    pub socket_path: Option<String>,
    pub host: Option<String>,
    pub host_short: Option<String>,
    pub user: Option<String>,
    pub uid: Option<i64>,
}

impl Facts {
    /// The value of one name, or `None` when the app does not know it yet.
    /// A name that does not exist prints nothing, as tmux does.
    pub fn value(&self, name: &str) -> Option<String> {
        match name {
            "session_name" => Some(self.session_name.clone()),
            "session_id" => Some(self.session_id.clone()),
            "session_windows" => Some(self.session_windows.to_string()),
            "session_created" => Some(self.session_created.to_string()),
            "session_activity" => Some(self.session_activity.to_string()),
            "session_attached" => Some(self.session_attached.to_string()),
            "session_path" => self.session_path.clone(),
            "session_group" => Some(self.session_group.clone()),
            "session_grouped" => Some(self.session_grouped.to_string()),
            "session_alerts" => Some(self.session_alerts.clone()),

            "window_id" => Some(self.window_id.clone()),
            "window_index" => Some(self.window_index.to_string()),
            "window_name" => Some(self.window_name.clone()),
            "window_active" => Some(self.window_active.to_string()),
            "window_width" => Some(self.window_width.to_string()),
            "window_height" => Some(self.window_height.to_string()),
            "window_panes" => Some(self.window_panes.to_string()),
            "window_activity" => Some(self.window_activity.to_string()),
            "window_zoomed_flag" => Some(self.window_zoomed_flag.to_string()),
            "window_flags" => Some(self.window_flags.clone()),
            "window_raw_flags" => Some(self.window_raw_flags.clone()),
            "window_last_flag" => Some(self.window_last_flag.to_string()),
            "window_bell_flag" => Some(self.window_bell_flag.to_string()),
            "window_activity_flag" => Some(self.window_activity_flag.to_string()),
            "window_silence_flag" => Some(self.window_silence_flag.to_string()),
            "window_layout" => self.window_layout.clone(),

            "pane_id" => Some(self.pane_id.clone()),
            "pane_index" => Some(self.pane_index.to_string()),
            "pane_pid" => self.pane_pid.map(|v| v.to_string()),
            "pane_tty" => self.pane_tty.clone(),
            "pane_title" => Some(self.pane_title.clone()),
            "pane_active" => Some(self.pane_active.to_string()),
            "pane_width" => Some(self.pane_width.to_string()),
            "pane_height" => Some(self.pane_height.to_string()),
            "pane_left" => Some(self.pane_left.to_string()),
            "pane_top" => Some(self.pane_top.to_string()),
            "pane_current_path" => self.pane_current_path.clone(),
            "pane_current_command" => self.pane_current_command.clone(),
            "pane_start_command" => self.pane_start_command.clone(),
            "pane_start_path" => self.pane_start_path.clone(),
            "pane_dead" => Some(self.pane_dead.to_string()),
            "pane_dead_status" => self.pane_dead_status.map(|v| v.to_string()),
            "pane_in_mode" => Some(self.pane_in_mode.to_string()),
            "pane_mode" => Some(self.pane_mode.clone()),
            "pane_pipe" => Some(self.pane_pipe.to_string()),
            "pane_marked" => Some(self.pane_marked.to_string()),
            "pane_at_left" => Some(self.pane_at_left.to_string()),
            "pane_at_right" => Some(self.pane_at_right.to_string()),
            "pane_at_top" => Some(self.pane_at_top.to_string()),
            "pane_at_bottom" => Some(self.pane_at_bottom.to_string()),

            "cursor_x" => self.cursor_x.map(|v| v.to_string()),
            "cursor_y" => self.cursor_y.map(|v| v.to_string()),
            "cursor_flag" => self.cursor_flag.map(|v| v.to_string()),
            "alternate_on" => self.alternate_on.map(|v| v.to_string()),
            "history_size" => self.history_size.map(|v| v.to_string()),
            "history_limit" => self.history_limit.map(|v| v.to_string()),
            "mouse_any_flag" => self.mouse_any_flag.map(|v| v.to_string()),
            "mouse_all_flag" => self.mouse_all_flag.map(|v| v.to_string()),
            "mouse_button_flag" => self.mouse_button_flag.map(|v| v.to_string()),
            "mouse_standard_flag" => self.mouse_standard_flag.map(|v| v.to_string()),
            "mouse_sgr_flag" => self.mouse_sgr_flag.map(|v| v.to_string()),

            "version" => Some(self.version.clone()),
            "pid" => self.pid.map(|v| v.to_string()),
            "start_time" => self.start_time.map(|v| v.to_string()),
            "socket_path" => self.socket_path.clone(),
            "host" => self.host.clone(),
            "host_short" => self.host_short.clone(),
            "user" => self.user.clone(),
            "uid" => self.uid.map(|v| v.to_string()),
            _ => None,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn sample() -> Facts {
        Facts {
            session_name: "main".into(),
            session_id: "$1".into(),
            session_windows: 1,
            session_created: 1700000000,
            session_activity: 1700000001,
            session_attached: 0,
            session_path: Some("/tmp".into()),
            session_group: String::new(),
            session_grouped: 0,
            session_alerts: String::new(),
            window_id: "@1".into(),
            window_index: 0,
            window_name: "sh".into(),
            window_active: 1,
            window_width: 80,
            window_height: 24,
            window_panes: 1,
            window_activity: 1700000001,
            window_zoomed_flag: 0,
            window_flags: "*".into(),
            window_raw_flags: "*".into(),
            window_last_flag: 0,
            window_bell_flag: 0,
            window_activity_flag: 0,
            window_silence_flag: 0,
            window_layout: Some("b25e,80x24,0,0,1".into()),
            pane_id: "%1".into(),
            pane_index: 0,
            pane_pid: Some(4242),
            pane_tty: Some("/dev/pts/7".into()),
            pane_title: "bash".into(),
            pane_active: 1,
            pane_width: 80,
            pane_height: 24,
            pane_left: 0,
            pane_top: 0,
            pane_current_path: Some("/home/user".into()),
            pane_current_command: Some("vim".into()),
            pane_start_command: Some("vim".into()),
            pane_start_path: Some("/home/user".into()),
            pane_dead: 0,
            pane_dead_status: Some(0),
            pane_in_mode: 0,
            pane_mode: String::new(),
            pane_pipe: 0,
            pane_marked: 0,
            pane_at_left: 1,
            pane_at_right: 1,
            pane_at_top: 1,
            pane_at_bottom: 1,
            cursor_x: Some(0),
            cursor_y: Some(0),
            cursor_flag: Some(1),
            alternate_on: Some(0),
            history_size: Some(0),
            history_limit: Some(2000),
            mouse_any_flag: Some(0),
            mouse_all_flag: Some(0),
            mouse_button_flag: Some(0),
            mouse_standard_flag: Some(0),
            mouse_sgr_flag: Some(0),
            version: "3.5a".into(),
            pid: Some(999),
            start_time: Some(1700000000),
            socket_path: Some("/tmp/tmux-1000/default".into()),
            host: Some("testhost".into()),
            host_short: Some("testhost".into()),
            user: Some("tester".into()),
            uid: Some(1000),
        }
    }

    #[test]
    fn session_names() {
        let f = sample();
        for name in [
            "session_name",
            "session_id",
            "session_windows",
            "session_created",
            "session_activity",
            "session_attached",
            "session_path",
            "session_group",
            "session_grouped",
            "session_alerts",
        ] {
            assert!(f.value(name).is_some(), "{name}");
        }
    }

    #[test]
    fn window_names() {
        let f = sample();
        for name in [
            "window_id",
            "window_index",
            "window_name",
            "window_active",
            "window_width",
            "window_height",
            "window_panes",
            "window_activity",
            "window_zoomed_flag",
            "window_flags",
            "window_raw_flags",
            "window_last_flag",
            "window_bell_flag",
            "window_activity_flag",
            "window_silence_flag",
            "window_layout",
        ] {
            assert!(f.value(name).is_some(), "{name}");
        }
    }

    #[test]
    fn pane_names() {
        let f = sample();
        for name in [
            "pane_id",
            "pane_index",
            "pane_pid",
            "pane_tty",
            "pane_title",
            "pane_active",
            "pane_width",
            "pane_height",
            "pane_left",
            "pane_top",
            "pane_current_path",
            "pane_current_command",
            "pane_start_command",
            "pane_start_path",
            "pane_dead",
            "pane_dead_status",
            "pane_in_mode",
            "pane_mode",
            "pane_pipe",
            "pane_marked",
            "pane_at_left",
            "pane_at_right",
            "pane_at_top",
            "pane_at_bottom",
        ] {
            assert!(f.value(name).is_some(), "{name}");
        }
    }

    #[test]
    fn screen_names() {
        let f = sample();
        for name in [
            "cursor_x",
            "cursor_y",
            "cursor_flag",
            "alternate_on",
            "history_size",
            "history_limit",
            "mouse_any_flag",
            "mouse_all_flag",
            "mouse_button_flag",
            "mouse_standard_flag",
            "mouse_sgr_flag",
        ] {
            assert!(f.value(name).is_some(), "{name}");
        }
    }

    #[test]
    fn server_names() {
        let f = sample();
        for name in [
            "version",
            "pid",
            "start_time",
            "socket_path",
            "host",
            "host_short",
            "user",
            "uid",
        ] {
            assert!(f.value(name).is_some(), "{name}");
        }
    }

    #[test]
    fn unknown_is_none() {
        let f = sample();
        assert_eq!(f.value("nope"), None);
        assert_eq!(f.value(""), None);
    }

    #[test]
    fn unknown_values_are_none() {
        let mut f = sample();
        f.pane_pid = None;
        f.pane_tty = None;
        f.cursor_x = None;
        assert_eq!(f.value("pane_pid"), None);
        assert_eq!(f.value("pane_tty"), None);
        assert_eq!(f.value("cursor_x"), None);
    }
}