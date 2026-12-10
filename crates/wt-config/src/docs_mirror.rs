//! docs/configuration.md mirrors the keys the loader reads (AGENTS.md). The
//! keys come from the serde types each section deserializes into, so a field
//! added, renamed or removed without its documentation fails here.

use super::*;
use serde::de::value::{Error, StrDeserializer};
use serde::de::{self, IntoDeserializer, MapAccess, Visitor};

/// Each section the loader reads and the type it deserializes it into.
fn sections() -> Vec<(&'static str, BTreeSet<String>)> {
    vec![
        ("instance", keys::<InstanceRaw>()),
        ("paths", keys::<RawPaths>()),
        ("tmux", keys::<TmuxConfig>()),
        ("branch", keys::<BranchConfig>()),
        ("environments.staging", keys::<EnvironmentConfig>()),
        ("environments.production", keys::<EnvironmentConfig>()),
        ("checks", keys::<CheckConfig>()),
        ("notify", keys::<NotifyConfig>()),
        ("history", keys::<HistoryConfig>()),
        ("remotes", keys::<RawRemote>()),
        ("managed", keys::<RawManaged>()),
        ("lifecycle", keys::<LifecycleConfig>()),
        ("backend", keys::<BackendRaw>()),
        ("resources", keys::<crate::ResourcesConfig>()),
        ("dev_server", keys::<DevServerConfig>()),
        ("issue_tracker", keys::<RawIssueTracker>()),
        ("harness", keys::<HarnessRaw>()),
        ("guides", keys::<GuidesConfig>()),
        ("github", keys::<GithubConfig>()),
        ("review_bot", keys::<RawReviewBot>()),
        ("diff", keys::<DiffConfig>()),
        ("editor", keys::<EditorConfig>()),
        ("ui", keys::<UiConfig>()),
        ("skills", keys::<SkillsSection>()),
        ("manager", keys::<ManagerSection>()),
        ("update", keys::<StartupCheckSection>()),
        ("maintenance", keys::<MaintenanceSection>()),
        ("service", keys::<ServiceSection>()),
        ("actions", keys::<RawAction>()),
        ("mcp_servers", keys::<McpServerConfig>()),
        ("automations", keys::<RawAutomation>()),
    ]
}

fn code_keys() -> BTreeSet<String> {
    sections()
        .into_iter()
        .flat_map(|(section, keys)| keys.into_iter().map(move |key| format!("{section}.{key}")))
        .collect()
}

/// The table above has to name every section the loader reads: each name
/// load.rs passes to `section`, `optional_section` or `raw.get`.
#[test]
fn docs_mirror_section_table_matches_the_loader() {
    let source = std::fs::read_to_string(concat!(env!("CARGO_MANIFEST_DIR"), "/src/load.rs"))
        .expect("read load.rs");
    let read = regex::Regex::new(
        r#"(?:\bsection|optional_section::<[\w:]+>)\(&raw, "(\w+)"|\braw\.get\("(\w+)"\)"#,
    )
    .expect("literal regex");
    let loaded: BTreeSet<&str> = read
        .captures_iter(&source)
        .filter_map(|found| found.get(1).or_else(|| found.get(2)))
        .map(|name| name.as_str())
        .collect();
    let listed: BTreeSet<&str> = sections()
        .iter()
        .map(|(section, _)| section.split('.').next().unwrap_or(section))
        .collect();
    assert_eq!(
        loaded, listed,
        "the sections load.rs reads differ from this test's table"
    );
}

#[test]
fn docs_mirror_every_key_is_in_configuration_md() {
    let doc = std::fs::read_to_string(concat!(
        env!("CARGO_MANIFEST_DIR"),
        "/../../docs/configuration.md"
    ))
    .expect("read docs/configuration.md");
    let documented = doc_keys(&doc);
    let code = code_keys();
    // A row may document a whole table: `resources` covers its keys.
    let covers = |row: &str, key: &str| {
        key == row
            || key
                .strip_prefix(row)
                .is_some_and(|rest| rest.starts_with('.'))
    };
    let missing: Vec<&String> = code
        .iter()
        .filter(|key| !documented.iter().any(|row| covers(row, key)))
        .collect();
    let stale: Vec<&String> = documented
        .iter()
        .filter(|row| !code.iter().any(|key| covers(row, key)))
        .collect();
    assert!(
        missing.is_empty() && stale.is_empty(),
        "docs/configuration.md and the loader disagree.\nRead by the loader, no table row in configuration.md: {missing:#?}\nA table row in configuration.md, not read by the loader: {stale:#?}"
    );
}

/// `section.key` for the first cell of each table row under a heading that
/// names a section (`## \`[branch]\``, `## \`[[checks]]\``). Deeper headings
/// without a section name stay in their section.
fn doc_keys(doc: &str) -> BTreeSet<String> {
    let mut keys = BTreeSet::new();
    let mut current: Vec<String> = Vec::new();
    let mut fenced = false;
    for line in doc.lines() {
        if line.starts_with("```") {
            fenced = !fenced;
            continue;
        }
        if fenced {
            continue;
        }
        if line.starts_with('#') {
            let named: Vec<String> = spans(line)
                .filter_map(|span| {
                    span.trim_start_matches('[')
                        .strip_suffix(']')
                        .map(|name| name.trim_end_matches(']').to_owned())
                })
                .collect();
            if !named.is_empty() {
                current = named;
            } else if line.starts_with("## ") || line.starts_with("# ") {
                current.clear();
            }
            continue;
        }
        let Some(cell) = line.strip_prefix('|').and_then(|row| row.split('|').next()) else {
            continue;
        };
        for key in spans(cell) {
            for section in &current {
                keys.insert(format!("{section}.{key}"));
            }
        }
    }
    keys
}

fn spans(line: &str) -> impl Iterator<Item = &str> {
    line.split('`').skip(1).step_by(2)
}

/// Every key `T` reads, dotted: a field whose type is a table (a struct)
/// contributes its own keys; maps, arrays and values are keys themselves.
fn keys<T: DeserializeOwned>() -> BTreeSet<String> {
    let mut keys = BTreeSet::new();
    let mut routes = vec![Vec::new()];
    while let Some(route) = routes.pop() {
        let mut fields = None;
        let _ = T::deserialize(Probe {
            route: &route,
            fields: &mut fields,
        });
        match fields {
            Some(fields) => routes.extend(fields.iter().map(|field| {
                let mut next = route.clone();
                next.push(*field);
                next
            })),
            None => {
                keys.insert(route.join("."));
            }
        }
    }
    keys
}

/// Walks `route` into nested structs and reports the field names of the
/// struct at its end. serde passes a struct's field names before reading
/// any of them, so the probe never has to produce a value.
struct Probe<'a> {
    route: &'a [&'static str],
    fields: &'a mut Option<&'static [&'static str]>,
}

impl<'de> de::Deserializer<'de> for Probe<'_> {
    type Error = Error;

    fn deserialize_any<V: Visitor<'de>>(self, _: V) -> Result<V::Value, Error> {
        Err(de::Error::custom("not a table"))
    }

    fn deserialize_struct<V: Visitor<'de>>(
        self,
        _: &'static str,
        fields: &'static [&'static str],
        visitor: V,
    ) -> Result<V::Value, Error> {
        match self.route.split_first() {
            None => {
                *self.fields = Some(fields);
                Err(de::Error::custom("probed"))
            }
            Some((field, rest)) => visitor.visit_map(Field {
                key: Some(field),
                value: Some(Probe {
                    route: rest,
                    fields: self.fields,
                }),
            }),
        }
    }

    fn deserialize_option<V: Visitor<'de>>(self, visitor: V) -> Result<V::Value, Error> {
        visitor.visit_some(self)
    }

    fn deserialize_newtype_struct<V: Visitor<'de>>(
        self,
        _: &'static str,
        visitor: V,
    ) -> Result<V::Value, Error> {
        visitor.visit_newtype_struct(self)
    }

    serde::forward_to_deserialize_any! {
        bool i8 i16 i32 i64 i128 u8 u16 u32 u64 u128 f32 f64 char str string
        bytes byte_buf unit unit_struct seq tuple tuple_struct map enum
        identifier ignored_any
    }
}

/// A table holding one field, the next step of the route.
struct Field<'a> {
    key: Option<&'static str>,
    value: Option<Probe<'a>>,
}

impl<'de> MapAccess<'de> for Field<'_> {
    type Error = Error;

    fn next_key_seed<K: de::DeserializeSeed<'de>>(
        &mut self,
        seed: K,
    ) -> Result<Option<K::Value>, Error> {
        self.key
            .take()
            .map(|key| {
                let key: StrDeserializer<'_, Error> = key.into_deserializer();
                seed.deserialize(key)
            })
            .transpose()
    }

    fn next_value_seed<V: de::DeserializeSeed<'de>>(&mut self, seed: V) -> Result<V::Value, Error> {
        seed.deserialize(self.value.take().expect("one value per key"))
    }
}

#[test]
fn probe_reads_nested_tables_and_stops_at_values() {
    let github = keys::<GithubConfig>();
    assert!(github.contains("events.port"), "{github:?}");
    assert!(github.contains("reviewers"), "{github:?}");
    assert!(!github.contains("events"), "{github:?}");
}
