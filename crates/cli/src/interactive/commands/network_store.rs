//! Network policy store edits (moved from the retired
//! `commands/network.rs`): allow/deny host lists + the default policy.
//!
//! Edits round-trip `config.toml` through `toml_edit` so user comments,
//! formatting, and key order survive, and each load→mutate→save cycle runs
//! under the runtime's fd-lock helper so two concurrent CLI sessions
//! serialize instead of silently dropping each other's edits (last writer
//! no longer wins whole-file). The lock is shared with the other
//! config.toml writers — `persist_root_string_key`, workspace trust, and
//! the first-run wizard's batched persist all route through the same
//! helper. Known limitation: the whole-file writers (trust, wizard,
//! root-key persists) serialize correctly but still drop comments and
//! re-sort keys on THEIR edits; only this store is format-preserving.

use std::fs;
use std::path::Path;

use anyhow::{Context, bail};
use toml_edit::{DocumentMut, Item, Table, Value as TomlValue};

use codesmith_agent_runtime::network_policy::{host_from_url, normalize_host};
// Generic over any path despite the name: same fd-lock + WouldBlock-retry
// pattern this store needs, derived from a sibling `<file>.toml.lock`.
use codesmith_agent_runtime::settings_file::with_settings_lock;

pub(crate) fn network_inner(
    arg: Option<&str>,
    config_path: Option<&Path>,
) -> anyhow::Result<String> {
    let raw = arg.map(str::trim).unwrap_or("");
    if raw.is_empty() || raw.eq_ignore_ascii_case("list") {
        return list_policy(config_path);
    }

    let mut parts = raw.split_whitespace();
    let Some(command) = parts.next() else {
        return list_policy(config_path);
    };
    let command = command.to_ascii_lowercase();

    match command.as_str() {
        "allow" | "deny" | "remove" | "forget" => {
            let Some(host_arg) = parts.next() else {
                bail!("Usage: /network {command} <host>");
            };
            if parts.next().is_some() {
                bail!("Usage: /network {command} <host>");
            }
            let host = normalize_host_arg(host_arg)?;
            let edit = match command.as_str() {
                "allow" => NetworkEdit::Allow,
                "deny" => NetworkEdit::Deny,
                _ => NetworkEdit::Remove,
            };
            update_host(edit, &host, config_path)
        }
        "default" => {
            let Some(value) = parts.next() else {
                bail!("Usage: /network default <allow|deny|prompt>");
            };
            if parts.next().is_some() {
                bail!("Usage: /network default <allow|deny|prompt>");
            }
            update_default(value, config_path)
        }
        _ => bail!(usage()),
    }
}

fn usage() -> &'static str {
    "Usage: /network [list|allow <host>|deny <host>|remove <host>|default <allow|deny|prompt>]"
}

#[derive(Clone, Copy)]
enum NetworkEdit {
    Allow,
    Deny,
    Remove,
}

fn list_policy(config_path: Option<&Path>) -> anyhow::Result<String> {
    let path = super::auto_route::config_toml_path(config_path)?;
    let doc = load_config_doc(&path)?;
    let network = doc.get("network").and_then(Item::as_table);
    let default = network
        .and_then(|table| table.get("default"))
        .and_then(Item::as_str)
        .unwrap_or("prompt");
    let allow = network
        .map(|table| string_array(table, "allow"))
        .unwrap_or_default();
    let deny = network
        .map(|table| string_array(table, "deny"))
        .unwrap_or_default();

    Ok(format!(
        "Network policy ({})\n\
         default = {default}\n\
         allow = {}\n\
         deny = {}\n\n\
         Use `/network allow <host>` to allow a host, `/network deny <host>` to block it, or `/network remove <host>` to clear an entry.",
        path.display(),
        display_list(&allow),
        display_list(&deny)
    ))
}

fn update_host(
    edit: NetworkEdit,
    host: &str,
    config_path: Option<&Path>,
) -> anyhow::Result<String> {
    let path = super::auto_route::config_toml_path(config_path)?;
    with_settings_lock(&path, || {
        let mut doc = load_config_doc(&path)?;
        let network = network_table_mut(&mut doc)?;

        match edit {
            NetworkEdit::Allow => {
                remove_host(network, "deny", host)?;
                add_host(network, "allow", host)?;
            }
            NetworkEdit::Deny => {
                remove_host(network, "allow", host)?;
                add_host(network, "deny", host)?;
            }
            NetworkEdit::Remove => {
                remove_host(network, "allow", host)?;
                remove_host(network, "deny", host)?;
            }
        }

        save_config_doc(&path, &doc)?;
        let action = match edit {
            NetworkEdit::Allow => "allowed",
            NetworkEdit::Deny => "denied",
            NetworkEdit::Remove => "removed",
        };
        Ok(format!(
            "Network host {action}: {host}\nSaved to {}. The running session keeps the policy it loaded; the change applies at the next session start.",
            path.display()
        ))
    })
}

fn update_default(value: &str, config_path: Option<&Path>) -> anyhow::Result<String> {
    let normalized = match value.trim().to_ascii_lowercase().as_str() {
        "allow" => "allow",
        "deny" | "block" => "deny",
        "prompt" | "ask" => "prompt",
        _ => bail!("Usage: /network default <allow|deny|prompt>"),
    };

    let path = super::auto_route::config_toml_path(config_path)?;
    with_settings_lock(&path, || {
        let mut doc = load_config_doc(&path)?;
        let network = network_table_mut(&mut doc)?;
        network.insert("default", toml_edit::value(normalized));
        save_config_doc(&path, &doc)?;

        Ok(format!(
            "Network default set to {normalized}\nSaved to {}. The running session keeps the policy it loaded; the change applies at the next session start.",
            path.display()
        ))
    })
}

fn load_config_doc(path: &Path) -> anyhow::Result<DocumentMut> {
    if !path.exists() {
        return Ok(DocumentMut::new());
    }
    let raw = fs::read_to_string(path)
        .with_context(|| format!("failed to read config at {}", path.display()))?;
    raw.parse::<DocumentMut>()
        .with_context(|| format!("failed to parse config at {}", path.display()))
}

fn save_config_doc(path: &Path, doc: &DocumentMut) -> anyhow::Result<()> {
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent)
            .with_context(|| format!("failed to create config directory {}", parent.display()))?;
    }
    codesmith_agent_runtime::utils::write_atomic(path, doc.to_string().as_bytes())
        .with_context(|| format!("failed to write config at {}", path.display()))
}

fn network_table_mut(doc: &mut DocumentMut) -> anyhow::Result<&mut Table> {
    let entry = doc
        .entry("network")
        .or_insert_with(|| Item::Table(Table::new()));
    // No default/audit keys are inserted here: the runtime's deserialization
    // applies those defaults when the keys are absent, and writing them
    // unconditionally mutated keys the user never asked to change on every
    // `/network allow <host>` edit.
    entry
        .as_table_mut()
        .context("`network` section in config.toml must be a table")
}

fn string_array(table: &Table, key: &str) -> Vec<String> {
    table
        .get(key)
        .and_then(Item::as_array)
        .into_iter()
        .flatten()
        .filter_map(TomlValue::as_str)
        .map(ToString::to_string)
        .collect()
}

fn string_array_mut<'a>(
    table: &'a mut Table,
    key: &str,
) -> anyhow::Result<&'a mut toml_edit::Array> {
    let value = table
        .entry(key)
        .or_insert_with(|| Item::Value(TomlValue::Array(toml_edit::Array::new())));
    value
        .as_array_mut()
        .with_context(|| format!("`network.{key}` must be an array of strings"))
}

fn add_host(table: &mut Table, key: &str, host: &str) -> anyhow::Result<()> {
    let list = string_array_mut(table, key)?;
    if !list
        .iter()
        .filter_map(TomlValue::as_str)
        .any(|existing| normalize_host(existing) == host)
    {
        list.push(host.to_string());
    }
    Ok(())
}

fn remove_host(table: &mut Table, key: &str, host: &str) -> anyhow::Result<()> {
    // Nothing to remove from an absent list — and creating an empty one
    // here wrote `allow = []` / `deny = []` into a config that had no
    // `[network]` lists at all.
    let Some(item) = table.get_mut(key) else {
        return Ok(());
    };
    let list = item
        .as_array_mut()
        .with_context(|| format!("`network.{key}` must be an array of strings"))?;
    list.retain(|value| {
        value
            .as_str()
            .is_none_or(|existing| normalize_host(existing) != host)
    });
    Ok(())
}

fn normalize_host_arg(input: &str) -> anyhow::Result<String> {
    let trimmed = input.trim();
    // Scheme detection is case-insensitive (RFC 3986 schemes): `HTTPS://…`
    // used to fall through to the "not a URL path" bail even though the
    // URL parser behind it accepts uppercase schemes.
    let lower = trimmed.to_ascii_lowercase();
    let host = if lower.starts_with("http://") || lower.starts_with("https://") {
        host_from_url(trimmed).context("URL must include a host")?
    } else {
        // An authority is not a host: with the port (or userinfo) kept in
        // the entry it never matched a request — the decider is consulted
        // with the URL's host alone.
        if trimmed.contains("://")
            || trimmed.contains('/')
            || trimmed.contains(':')
            || trimmed.contains('@')
        {
            bail!(
                "Pass a host like `github.com` (no scheme, port, path or userinfo), not {trimmed:?}"
            );
        }
        trimmed.to_string()
    };

    let normalized = normalize_host(&host);
    if normalized.is_empty() {
        bail!("host cannot be empty");
    }
    Ok(normalized)
}

fn display_list(values: &[String]) -> String {
    if values.is_empty() {
        "[]".to_string()
    } else {
        format!("[{}]", values.join(", "))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use codesmith_agent_runtime::test_support::{EnvVarGuard, lock_test_env};

    /// Point `CODESMITH_CONFIG_PATH` at a temp file seeded with `raw` and
    /// return the guard (keep it alive for the whole test — dropping it
    /// restores the env var), the temp dir, and the file's path. The env
    /// lock serializes the mutation against every other env-mutating test.
    /// Without the redirect every edit lands in the user's real
    /// `~/.codesmith/config.toml`.
    fn scoped_config(raw: &str) -> (EnvVarGuard, tempfile::TempDir, std::path::PathBuf) {
        let dir = tempfile::TempDir::new().expect("tempdir");
        let path = dir.path().join("config.toml");
        std::fs::write(&path, raw).expect("seed config");
        let guard = EnvVarGuard::set("CODESMITH_CONFIG_PATH", &path);
        (guard, dir, path)
    }

    #[test]
    fn edits_preserve_comments_and_key_order() {
        let _env = lock_test_env();
        let seed = "# user-managed config\n\
                    theme = \"dark\" # keep my theme\n\n\
                    [network]\n\
                    # trusted hosts\n\
                    allow = [\"registry.npmjs.org\"]\n";
        let (_guard, _dir, path) = scoped_config(seed);

        let out = network_inner(Some("allow api.example.com"), None).expect("edit succeeds");

        // Found in the review: it said "Retry the command now" — every tool
        // context holds the decider built at engine spawn, so the retry hit
        // the same prompt.
        assert!(out.contains("next session start"), "{out}");
        assert!(!out.contains("Retry the command now"), "{out}");

        let body = fs::read_to_string(&path).expect("reread config");
        // Comments, key order, and unrelated sections survive the edit.
        assert!(body.contains("# user-managed config"));
        assert!(body.contains("# keep my theme"));
        assert!(body.contains("# trusted hosts"));
        let theme_pos = body.find("theme").expect("theme key kept");
        let network_pos = body.find("[network]").expect("network section kept");
        assert!(
            theme_pos < network_pos,
            "top-level keys stay before sections"
        );
        assert!(body.contains("\"registry.npmjs.org\""));
        assert!(body.contains("\"api.example.com\""));
    }

    #[test]
    fn default_edit_creates_only_the_default_key() {
        let _env = lock_test_env();
        let seed = "";
        let (_guard, _dir, path) = scoped_config(seed);

        let out = network_inner(Some("default deny"), None).expect("edit succeeds");
        // The same truth the host edits print: no decider in a running
        // session re-reads the file, so the new default is for the next one.
        assert!(out.contains("next session start"), "{out}");

        let body = fs::read_to_string(&path).expect("reread config");
        assert!(body.contains("default = \"deny\""));
        // The runtime deserializes absent keys with its own defaults; the
        // edit must not materialize them into the file.
        assert!(!body.contains("audit"));
        assert!(!body.contains("allow"));
        assert!(!body.contains("deny = ["));
    }

    #[test]
    fn list_reads_the_written_policy() {
        let _env = lock_test_env();
        let seed = "[network]\nallow = [\"api.example.com\"]\ndefault = \"deny\"\n";
        let (_guard, _dir, _path) = scoped_config(seed);

        let out = network_inner(Some("list"), None).expect("list succeeds");
        assert!(out.contains("api.example.com"));
        assert!(out.contains("default = deny"));
    }

    #[test]
    fn deny_then_remove_moves_the_host_across_lists() {
        let _env = lock_test_env();
        let (_guard, _dir, _path) = scoped_config("[network]\nallow = [\"api.example.com\"]\n");

        network_inner(Some("deny api.example.com"), None).expect("deny");
        let out = network_inner(Some("list"), None).expect("list");
        assert!(out.contains("deny = [api.example.com]"), "{out}");
        assert!(out.contains("allow = []"), "deny removes from allow: {out}");

        network_inner(Some("remove api.example.com"), None).expect("remove");
        let out = network_inner(Some("list"), None).expect("list");
        assert!(out.contains("allow = []"), "{out}");
        assert!(out.contains("deny = []"), "{out}");
    }

    #[test]
    fn urls_and_host_spellings_normalize_to_one_entry() {
        let _env = lock_test_env();
        let (_guard, _dir, _path) = scoped_config("");

        // A URL argument contributes its host (scheme and host case folded).
        network_inner(Some("allow https://GitHub.COM/owner/repo"), None).expect("url allow");
        // The bare host and the FQDN form normalize onto the same entry.
        network_inner(Some("ALLOW GitHub.com."), None).expect("bare allow");

        let out = network_inner(Some("list"), None).expect("list");
        assert!(
            out.matches("github.com").count() == 1,
            "one normalized entry, not one per spelling: {out}"
        );
    }

    #[test]
    fn host_arguments_that_are_not_hosts_are_refused() {
        let _env = lock_test_env();
        let (_guard, _dir, _path) = scoped_config("");
        let err =
            network_inner(Some("allow repo/repo"), None).expect_err("a URL path is not a host");
        assert!(err.to_string().contains("host like"), "{err}");
        assert!(
            network_inner(Some("allow ftp://mirror"), None).is_err(),
            "a non-http URL is refused as a path too"
        );
        assert!(
            network_inner(Some("allow https://"), None).is_err(),
            "a URL without a host is refused"
        );
        // Found in the review: an authority passed as a host kept its port
        // (or userinfo) in the entry and never matched a request.
        for arg in ["allow registry.internal:8443", "allow user@host"] {
            let err = network_inner(Some(arg), None).expect_err("an authority is not a host");
            assert!(err.to_string().contains("host like"), "{arg}: {err}");
        }
    }

    /// Found in the review: `remove` on a config with no `[network]`
    /// lists created them — `allow = []` and `deny = []` — and reported a
    /// removal although nothing was there.
    #[test]
    fn remove_on_a_config_without_lists_writes_no_empty_arrays() {
        let _env = lock_test_env();
        let (_guard, _dir, path) = scoped_config("");
        network_inner(Some("remove x.com"), None).expect("remove succeeds");
        let body = fs::read_to_string(&path).expect("reread config");
        assert!(
            !body.contains("allow = []") && !body.contains("deny = []"),
            "{body}"
        );
    }

    /// Found in the review: `/network` always edited the default config
    /// file — a session started with `--config ~/work.toml` had its rules
    /// written elsewhere, where this configuration never reads them.
    #[test]
    fn the_session_config_path_wins_over_the_environment() {
        let _env = lock_test_env();
        let (_guard, _dir, env_path) = scoped_config("[network]\nallow = []\n");
        let other = tempfile::tempdir().expect("tempdir");
        let session_path = other.path().join("work.toml");
        std::fs::write(&session_path, "[network]\n").expect("seed");

        network_inner(Some("allow api.example.com"), Some(&session_path)).expect("edit succeeds");

        let edited = fs::read_to_string(&session_path).expect("reread");
        assert!(
            edited.contains("api.example.com"),
            "the session's file: {edited}"
        );
        let untouched = fs::read_to_string(&env_path).expect("reread env config");
        assert!(
            !untouched.contains("api.example.com"),
            "the default file is not touched: {untouched}"
        );
    }

    #[test]
    fn usage_errors_are_rejected_up_front() {
        let _env = lock_test_env();
        let (_guard, _dir, _path) = scoped_config("");
        for arg in [
            "allow",              // missing host
            "deny host extra",    // extra word
            "remove a b",         // extra word
            "forget",             // missing host
            "default",            // missing value
            "default allow deny", // extra word
            "default maybe",      // not a policy
            "teleport host",      // unknown subcommand
        ] {
            assert!(
                network_inner(Some(arg), None).is_err(),
                "{arg:?} must be refused"
            );
        }
        // Unadvertised aliases still normalize to the canonical policy.
        network_inner(Some("default block"), None).expect("block → deny");
        let out = network_inner(Some("list"), None).expect("list");
        assert!(out.contains("default = deny"), "{out}");
        network_inner(Some("default ask"), None).expect("ask → prompt");
        let out = network_inner(Some("list"), None).expect("list");
        assert!(out.contains("default = prompt"), "{out}");
        // Bare and case-insensitive list forms.
        assert!(
            network_inner(None, None)
                .expect("bare list")
                .contains("Network policy")
        );
        assert!(
            network_inner(Some("LIST"), None)
                .expect("case-insensitive list")
                .contains("Network policy")
        );
    }

    #[test]
    fn a_config_that_does_not_parse_is_an_error_not_a_silent_reset() {
        let _env = lock_test_env();
        let (_guard, _dir, _path) = scoped_config("this is not [ valid toml");
        assert!(network_inner(Some("list"), None).is_err());
        assert!(network_inner(Some("allow x.com"), None).is_err());
    }
}
