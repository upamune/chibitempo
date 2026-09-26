//! `chibitempo commands`: every command with its arguments, generated from
//! the clap definitions so that it cannot drift from them.
//!
//! Argument types come from the value names used in the definitions:
//! `DURATION` (e.g. `30s`, `5m`), `JSON` (inline JSON, `@file` or `-`),
//! `TIMESTAMP` (RFC 3339), `N` (integer), `PATH`, `URL`, `IP`, `SIZE` (bytes,
//! or with `K`, `M`, `G`, `T`: powers of 1024); arguments with
//! a fixed set of values are `enum`, flags `boolean`, everything else
//! `string`.

use clap::{Arg, ArgAction, Command as ClapCommand, CommandFactory as _};
use serde_json::{Value, json};

use super::error::Exit;
use super::output::{Format, Out};

/// Value names and the types they stand for.
pub const VALUE_TYPES: &[(&str, &str)] = &[
    ("DURATION", "duration"),
    ("JSON", "json"),
    ("TIMESTAMP", "timestamp"),
    ("N", "integer"),
    ("PATH", "path"),
    ("URL", "url"),
    ("IP", "ip"),
    ("SIZE", "size"),
];

/// Value names of plain string arguments.
pub const STRING_NAMES: &[&str] = &[
    "NAME",
    "KEY",
    "TOKEN",
    "TEXT",
    "CRON",
    "ZONE",
    "CURSOR",
    "RUN_ID",
    "SCHEDULE_ID",
    "WORKER_ID",
    "METHOD",
    "FILTER",
];

fn value_name(a: &Arg) -> String {
    a.get_value_names()
        .and_then(|n| n.first())
        .map(|n| n.to_string())
        .unwrap_or_else(|| a.get_id().as_str().to_uppercase())
}

/// The type of an argument's value.
pub fn type_of(a: &Arg) -> &'static str {
    match a.get_action() {
        ArgAction::SetTrue | ArgAction::SetFalse => return "boolean",
        ArgAction::Count => return "count",
        _ => {}
    }
    if !a.get_possible_values().is_empty() {
        return "enum";
    }
    let name = value_name(a);
    VALUE_TYPES
        .iter()
        .find(|(n, _)| *n == name)
        .map(|(_, t)| *t)
        .unwrap_or("string")
}

fn arg_json(a: &Arg) -> Value {
    let takes_value = !matches!(
        a.get_action(),
        ArgAction::SetTrue | ArgAction::SetFalse | ArgAction::Count
    );
    let possible: Vec<Value> = a
        .get_possible_values()
        .iter()
        .filter(|p| !p.is_hide_set())
        .map(|p| {
            json!({
                "value": p.get_name(),
                "help": p.get_help().map(|h| h.to_string()),
            })
        })
        .collect();
    let defaults: Vec<String> = a
        .get_default_values()
        .iter()
        .map(|d| d.to_string_lossy().into_owned())
        .collect();
    let multiple = matches!(a.get_action(), ArgAction::Append)
        || a.get_num_args().is_some_and(|n| n.max_values() > 1);
    let mut aliases: Vec<String> = a
        .get_visible_aliases()
        .unwrap_or_default()
        .into_iter()
        .map(|s| format!("--{s}"))
        .collect();
    if let Some(shorts) = a.get_visible_short_aliases() {
        aliases.extend(shorts.into_iter().map(|c| format!("-{c}")));
    }
    json!({
        "name": a.get_id().as_str(),
        "long": a.get_long().map(|l| format!("--{l}")),
        "short": a.get_short().map(|s| format!("-{s}")),
        "aliases": aliases,
        "positional": a.is_positional(),
        "type": type_of(a),
        "value_name": if takes_value { Some(value_name(a)) } else { None },
        "required": a.is_required_set(),
        "multiple": multiple,
        "default": match defaults.as_slice() {
            [] => Value::Null,
            [one] => Value::from(one.as_str()),
            many => json!(many),
        },
        "env": a.get_env().map(|e| e.to_string_lossy().into_owned()),
        "possible_values": if possible.is_empty() { Value::Null } else { Value::Array(possible) },
        "help": a.get_help().map(|h| h.to_string()),
    })
}

fn is_builtin(a: &Arg) -> bool {
    matches!(a.get_id().as_str(), "help" | "version")
}

fn describe(cmd: &ClapCommand, path: &str) -> Value {
    let mut arguments = Vec::new();
    let mut options = Vec::new();
    let mut shared = Vec::new();
    for a in cmd
        .get_arguments()
        .filter(|a| !is_builtin(a) && !a.is_hide_set())
    {
        if a.is_global_set() {
            shared.push(Value::from(
                a.get_long()
                    .map(|l| format!("--{l}"))
                    .unwrap_or_else(|| a.get_id().to_string()),
            ));
        } else if a.is_positional() {
            arguments.push(arg_json(a));
        } else {
            options.push(arg_json(a));
        }
    }
    let subcommands: Vec<Value> = cmd
        .get_subcommands()
        .filter(|s| s.get_name() != "help")
        .map(|s| Value::from(s.get_name()))
        .collect();
    json!({
        "command": path,
        "aliases": cmd.get_all_aliases().collect::<Vec<_>>(),
        "summary": cmd.get_about().map(|s| s.to_string()),
        "description": cmd.get_long_about().or(cmd.get_about()).map(|s| s.to_string()),
        "subcommands": subcommands,
        "arguments": arguments,
        "options": options,
        "shared_options": shared,
    })
}

fn walk(cmd: &ClapCommand, path: &str, commands: &mut Vec<Value>, shared: &mut Vec<Value>) {
    for sub in cmd.get_subcommands().filter(|s| s.get_name() != "help") {
        let p = format!("{path} {}", sub.get_name());
        commands.push(describe(sub, &p));
        for a in sub
            .get_arguments()
            .filter(|a| a.is_global_set() && !a.is_hide_set())
        {
            let j = arg_json(a);
            if !shared.iter().any(|s| s["name"] == j["name"]) {
                shared.push(j);
            }
        }
        walk(sub, &p, commands, shared);
    }
}

/// The whole catalog.
pub fn catalog() -> Value {
    let mut root = crate::config::Cli::command();
    root.build();
    let mut commands = Vec::new();
    let mut shared = Vec::new();
    walk(&root, "chibitempo", &mut commands, &mut shared);
    json!({
        "name": "chibitempo",
        "version": env!("CARGO_PKG_VERSION"),
        "summary": root.get_about().map(|s| s.to_string()),
        "commands": commands,
        "shared_options": shared,
        "value_types": {
            "duration": "whole numbers with the units ms, s, m, h, d (lower case), compound with each unit at most once, largest first: 500ms, 30s, 5m, 1h30m, 2d; 0 for none where allowed; a bare number, any other unit, a repeated or out-of-order unit is an error",
            "json": "inline JSON, @path to read a file, or - to read standard input; numbers must fit a 64-bit float and nesting is limited to 120 levels",
            "timestamp": "RFC 3339, e.g. 2026-09-25T09:00:00Z",
            "integer": "a whole number",
            "enum": "one of possible_values",
            "boolean": "a flag without a value",
        },
        "output_formats": {
            "auto": "text on a terminal, json otherwise (the default)",
            "text": "tables and cards for people",
            "json": "the API's JSON or a documented wrapper, pretty-printed",
            "jsonl": "one compact JSON value per line: list items, stream events, else one document; where to continue a list as one JSON line on stderr ({\"next_cursor\"} / {\"next_after\"})",
            "none": "nothing on stdout; use the exit code",
        },
        "errors": "on stderr; in json/jsonl (and auto with stdout not a terminal, usage errors included): one line {\"error\": {\"code\", \"status\", \"message\", \"hint\"?, ...}}; notes are other stderr lines starting with note: or warning:",
        "exit_codes": Exit::TABLE
            .iter()
            .map(|(e, meaning)| json!({ "code": e.code(), "meaning": meaning }))
            .collect::<Vec<_>>(),
    })
}

/// Prints the catalog: JSON, or a short list of commands as text.
pub fn print(out: &Out) {
    let v = catalog();
    match out.format {
        Format::Text => {
            let rows: Vec<Vec<String>> = v["commands"]
                .as_array()
                .into_iter()
                .flatten()
                .filter(|c| c["subcommands"].as_array().is_none_or(Vec::is_empty))
                .map(|c| {
                    vec![
                        c["command"].as_str().unwrap_or_default().to_owned(),
                        c["summary"].as_str().unwrap_or_default().to_owned(),
                    ]
                })
                .collect();
            out.table(&["COMMAND", "SUMMARY"], &rows);
        }
        Format::Jsonl => {
            for c in v["commands"].as_array().into_iter().flatten() {
                out.doc(c);
            }
        }
        _ => out.doc(&v),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Every argument of a client command that takes a value has a known
    /// value name (or a fixed set of values), so its type is never a guess.
    #[test]
    fn every_value_has_a_known_type() {
        let v = catalog();
        let client = [
            "chibitempo run",
            "chibitempo schedule",
            "chibitempo worker",
            "chibitempo server status",
            "chibitempo api",
            "chibitempo env",
            "chibitempo mcp",
            "chibitempo guide",
            "chibitempo commands",
        ];
        let mut checked = 0;
        for c in v["commands"].as_array().expect("commands") {
            let path = c["command"].as_str().expect("path");
            if !client.iter().any(|p| path.starts_with(p)) {
                continue;
            }
            for a in c["arguments"]
                .as_array()
                .unwrap()
                .iter()
                .chain(c["options"].as_array().unwrap())
            {
                let Some(name) = a["value_name"].as_str() else {
                    continue;
                };
                checked += 1;
                let known = VALUE_TYPES.iter().any(|(n, _)| *n == name)
                    || STRING_NAMES.contains(&name)
                    || a["type"] == "enum";
                assert!(known, "{path} {}: unknown value name {name}", a["name"]);
            }
        }
        assert!(checked > 50, "{checked}");
        for a in v["shared_options"].as_array().unwrap() {
            let name = a["value_name"].as_str().unwrap_or_default();
            assert!(
                VALUE_TYPES.iter().any(|(n, _)| *n == name)
                    || STRING_NAMES.contains(&name)
                    || a["type"] == "enum",
                "{a}"
            );
        }
    }

    #[test]
    fn the_catalog_covers_the_command_tree() {
        let v = catalog();
        let paths: Vec<&str> = v["commands"]
            .as_array()
            .unwrap()
            .iter()
            .map(|c| c["command"].as_str().unwrap())
            .collect();
        for p in [
            "chibitempo run start",
            "chibitempo run execute",
            "chibitempo run describe",
            "chibitempo run list",
            "chibitempo run count",
            "chibitempo run show",
            "chibitempo run result",
            "chibitempo run wait",
            "chibitempo run cancel",
            "chibitempo run retry",
            "chibitempo run delete",
            "chibitempo run signal",
            "chibitempo run steps",
            "chibitempo run trace",
            "chibitempo schedule create",
            "chibitempo schedule update",
            "chibitempo schedule upsert",
            "chibitempo schedule describe",
            "chibitempo schedule list",
            "chibitempo schedule delete",
            "chibitempo schedule toggle",
            "chibitempo schedule pause",
            "chibitempo schedule unpause",
            "chibitempo schedule trigger",
            "chibitempo worker list",
            "chibitempo worker deregister",
            "chibitempo server status",
            "chibitempo server start-dev",
            "chibitempo api",
            "chibitempo env set",
            "chibitempo mcp",
            "chibitempo guide",
            "chibitempo commands",
            "chibitempo serve",
        ] {
            assert!(paths.contains(&p), "missing {p}");
        }
        let start = v["commands"]
            .as_array()
            .unwrap()
            .iter()
            .find(|c| c["command"] == "chibitempo run start")
            .unwrap();
        let workflow = start["options"]
            .as_array()
            .unwrap()
            .iter()
            .find(|a| a["name"] == "workflow")
            .unwrap();
        assert_eq!(workflow["short"], "-w");
        assert_eq!(workflow["required"], true);
        assert!(
            start["shared_options"]
                .as_array()
                .unwrap()
                .contains(&Value::from("--address"))
        );
        let run = v["commands"]
            .as_array()
            .unwrap()
            .iter()
            .find(|c| c["command"] == "chibitempo run")
            .unwrap();
        assert!(
            run["aliases"]
                .as_array()
                .unwrap()
                .contains(&Value::from("runs"))
        );
        let address = v["shared_options"]
            .as_array()
            .unwrap()
            .iter()
            .find(|a| a["name"] == "address")
            .unwrap();
        assert_eq!(address["env"], "CHIBITEMPO_URL");
        assert_eq!(address["type"], "url");
        assert_eq!(v["exit_codes"].as_array().unwrap().len(), 8);
    }
}
