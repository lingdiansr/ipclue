pub(crate) fn xdg_id_from_cgroup(content: &str) -> Option<String> {
    for line in content.lines() {
        let mut parts = line.splitn(3, ':');
        let hierarchy = parts.next()?;
        let controllers = parts.next()?;
        let path = parts.next()?;
        let prefixes: &[&str] = if hierarchy == "0" && controllers.is_empty() {
            &["app-flatpak-"]
        } else if controllers.split(',').any(|c| c == "name=systemd") {
            &["xdg-app-", "flatpak-", "app-flatpak-"]
        } else {
            continue;
        };
        let base = path.rsplit('/').next().unwrap_or(path);
        let Some(stem) = base.strip_suffix(".scope") else {
            continue;
        };
        for prefix in prefixes {
            let Some(rest) = stem.strip_prefix(prefix) else {
                continue;
            };
            let (id, _) = rest.split_once('-')?;
            if id.is_empty() {
                return None;
            }
            return Some(id.to_string());
        }
    }
    None
}

pub(crate) fn read_process_xdg_id(pid: u32) -> Option<String> {
    std::fs::read_to_string(format!("/proc/{pid}/cgroup"))
        .ok()
        .and_then(|content| xdg_id_from_cgroup(&content))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_cgroup_v2_flatpak_scope() {
        let content = "0::/user.slice/user-1000.slice/user@1000.service/app.slice/app-flatpak-org.gnome.Maps-3358.scope\n";
        assert_eq!(
            xdg_id_from_cgroup(content).as_deref(),
            Some("org.gnome.Maps")
        );
    }

    #[test]
    fn parses_cgroup_v1_flatpak_scopes() {
        let v1_flatpak = "1:name=systemd:/user.slice/user-1000.slice/session-1.scope/flatpak-org.example.App-42.scope\n";
        assert_eq!(
            xdg_id_from_cgroup(v1_flatpak).as_deref(),
            Some("org.example.App")
        );

        let v1_xdg_app =
            "2:name=systemd:/user.slice/user-1000.slice/xdg-app-org.example.Old-9.scope\n";
        assert_eq!(
            xdg_id_from_cgroup(v1_xdg_app).as_deref(),
            Some("org.example.Old")
        );
    }

    #[test]
    fn rejects_non_flatpak_and_malformed_scopes() {
        let host_scope = "0::/user.slice/user-1000.slice/user@1000.service/app.slice/app-org.gnome.Nautilus-1.scope\n";
        assert_eq!(xdg_id_from_cgroup(host_scope), None);

        let no_dash = "0::/user.slice/app-flatpak-org.gnome.Maps.scope\n";
        assert_eq!(xdg_id_from_cgroup(no_dash), None);

        let not_scope = "0::/user.slice/app-flatpak-org.gnome.Maps-1.service\n";
        assert_eq!(xdg_id_from_cgroup(not_scope), None);

        let unrelated = "0::/user.slice/session-1.scope\n";
        assert_eq!(xdg_id_from_cgroup(unrelated), None);
    }
}
