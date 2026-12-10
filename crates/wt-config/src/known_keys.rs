//! The keys each configuration section reads, taken from the serde types it
//! deserializes into. A key no section reads loads silently, so the loader
//! reports each one as a config warning; docs/configuration.md is checked
//! against the same keys (docs_mirror.rs).

use super::*;
use serde::de::value::{Error, StrDeserializer};
use serde::de::{self, IntoDeserializer, MapAccess, Visitor};

/// How a section's tables sit in the file.
#[derive(Clone, Copy)]
pub(super) enum Shape {
    /// One table: `[branch]`.
    Table,
    /// An array of tables: `[[actions]]`.
    Array,
    /// A table of named tables: `[mcp_servers.<name>]`.
    Named,
}

/// Each section the loader reads, how its tables sit in the file, and the
/// keys of the type it deserializes them into.
pub(super) fn sections() -> Vec<(&'static str, Shape, BTreeSet<String>)> {
    use Shape::{Array, Named, Table};
    vec![
        ("instance", Table, keys::<InstanceRaw>()),
        ("paths", Table, keys::<RawPaths>()),
        ("tmux", Table, keys::<TmuxConfig>()),
        ("branch", Table, keys::<BranchConfig>()),
        ("environments.staging", Table, keys::<EnvironmentConfig>()),
        (
            "environments.production",
            Table,
            keys::<EnvironmentConfig>(),
        ),
        ("checks", Array, keys::<CheckConfig>()),
        ("notify", Table, keys::<NotifyConfig>()),
        ("history", Table, keys::<HistoryConfig>()),
        ("remotes", Array, keys::<RawRemote>()),
        ("managed", Table, keys::<RawManaged>()),
        ("lifecycle", Table, keys::<LifecycleConfig>()),
        ("backend", Table, keys::<BackendRaw>()),
        ("resources", Table, keys::<crate::ResourcesConfig>()),
        ("dev_server", Table, keys::<DevServerConfig>()),
        ("issue_tracker", Table, keys::<RawIssueTracker>()),
        ("harness", Table, keys::<HarnessRaw>()),
        ("guides", Table, keys::<GuidesConfig>()),
        ("github", Table, keys::<GithubConfig>()),
        ("review_bot", Table, keys::<RawReviewBot>()),
        ("diff", Table, keys::<DiffConfig>()),
        ("editor", Table, keys::<EditorConfig>()),
        ("ui", Table, keys::<UiConfig>()),
        ("skills", Table, keys::<SkillsSection>()),
        ("manager", Table, keys::<ManagerSection>()),
        ("update", Table, keys::<StartupCheckSection>()),
        ("maintenance", Table, keys::<MaintenanceSection>()),
        ("service", Table, keys::<ServiceSection>()),
        ("actions", Array, keys::<RawAction>()),
        ("mcp_servers", Named, keys::<McpServerConfig>()),
        ("automations", Array, keys::<RawAutomation>()),
    ]
}

/// A warning for each key `raw` sets that no section reads, naming the
/// nearest key that is read when one is a likely misspelling. Retired keys
/// have their own warning (`retired_key_warnings`).
pub(super) fn unknown_key_warnings(raw: &toml::Value) -> Vec<String> {
    let Some(top) = raw.as_table() else {
        return Vec::new();
    };
    let sections = sections();
    let names: BTreeSet<&str> = sections
        .iter()
        .map(|(name, _, _)| name.split('.').next().unwrap_or(name))
        .collect();
    let mut warnings = Vec::new();
    for name in top.keys() {
        if names.contains(name.as_str())
            || RETIRED_KEYS
                .iter()
                .any(|(section, field, _)| section == name && retired_key_set(raw, section, field))
        {
            continue;
        }
        warnings.push(match nearest(name, names.iter().copied()) {
            Some(near) => format!("[{name}] is not a section; did you mean [{near}]?"),
            None => format!("[{name}] is not a section and has no effect"),
        });
    }
    for (name, shape, keys) in &sections {
        let Some(value) = name.split('.').try_fold(raw, |value, part| value.get(part)) else {
            continue;
        };
        let tables: Vec<(String, &toml::Table)> = match shape {
            Shape::Table => value
                .as_table()
                .map(|table| (format!("[{name}] "), table))
                .into_iter()
                .collect(),
            Shape::Array => value
                .as_array()
                .into_iter()
                .flatten()
                .enumerate()
                .filter_map(|(index, entry)| {
                    let table = entry.as_table()?;
                    let on = table.get("on").and_then(toml::Value::as_str);
                    if *name == "automations" && on.is_some_and(unknown_trigger) {
                        return None;
                    }
                    let id = table
                        .get("id")
                        .and_then(toml::Value::as_str)
                        .map(|id| format!(" (\"{id}\")"))
                        .unwrap_or_default();
                    Some((format!("{name}[{index}]{id}: "), table))
                })
                .collect(),
            Shape::Named => value
                .as_table()
                .into_iter()
                .flatten()
                .filter_map(|(child, entry)| {
                    Some((format!("[{name}.{child}] "), entry.as_table()?))
                })
                .collect(),
        };
        for (label, table) in tables {
            unknown_in(table, "", keys, &mut |key, near| {
                if matches!(shape, Shape::Table)
                    && RETIRED_KEYS
                        .iter()
                        .any(|(section, field, _)| section == name && *field == key)
                {
                    return;
                }
                warnings.push(match near {
                    Some(near) => {
                        format!("{label}{key} is not a setting; did you mean {near}?")
                    }
                    None => format!("{label}{key} is not a setting and has no effect"),
                });
            });
        }
    }
    warnings
}

/// Reports each key of `table` (at the dotted `prefix` within its section)
/// that `keys` neither names nor leads into, with the nearest of its
/// siblings that does.
fn unknown_in(
    table: &toml::Table,
    prefix: &str,
    keys: &BTreeSet<String>,
    report: &mut dyn FnMut(&str, Option<String>),
) {
    let dotted = |key: &str| {
        if prefix.is_empty() {
            key.to_owned()
        } else {
            format!("{prefix}.{key}")
        }
    };
    for (key, value) in table {
        let path = dotted(key);
        if keys.contains(&path) {
            continue;
        }
        if below(keys, &path).next().is_some() {
            if let Some(nested) = value.as_table() {
                unknown_in(nested, &path, keys, report);
            }
            continue;
        }
        let siblings: BTreeSet<&str> = if prefix.is_empty() {
            keys.iter()
                .map(|known| known.split('.').next().unwrap_or(known))
                .collect()
        } else {
            below(keys, prefix)
                .map(|rest| rest.split('.').next().unwrap_or(rest))
                .collect()
        };
        report(&path, nearest(key, siblings.into_iter()).map(&dotted));
    }
}

/// The keys under the dotted `path`, relative to it.
fn below<'a>(keys: &'a BTreeSet<String>, path: &'a str) -> impl Iterator<Item = &'a str> {
    keys.iter()
        .filter_map(move |known| known.strip_prefix(path)?.strip_prefix('.'))
}

/// The candidate within a small edit distance of `word`, the closest first.
fn nearest<'a>(word: &str, candidates: impl Iterator<Item = &'a str>) -> Option<&'a str> {
    candidates
        .map(|candidate| (distance(word, candidate), candidate))
        .filter(|(distance, _)| *distance <= 2 && *distance * 2 < word.chars().count())
        .min_by_key(|(distance, _)| *distance)
        .map(|(_, candidate)| candidate)
}

/// Edit distance over characters, counting a swap of neighbours as one edit
/// (optimal string alignment): `prot` is one edit from `port`.
fn distance(a: &str, b: &str) -> usize {
    let (a, b): (Vec<char>, Vec<char>) = (a.chars().collect(), b.chars().collect());
    let mut table = vec![vec![0; b.len() + 1]; a.len() + 1];
    for (i, row) in table.iter_mut().enumerate() {
        row[0] = i;
    }
    for (j, cell) in table[0].iter_mut().enumerate() {
        *cell = j;
    }
    for i in 1..=a.len() {
        for j in 1..=b.len() {
            let substitute = table[i - 1][j - 1] + usize::from(a[i - 1] != b[j - 1]);
            let mut best = substitute.min(table[i - 1][j] + 1).min(table[i][j - 1] + 1);
            if i > 1 && j > 1 && a[i - 1] == b[j - 2] && a[i - 2] == b[j - 1] {
                best = best.min(table[i - 2][j - 2] + 1);
            }
            table[i][j] = best;
        }
    }
    table[a.len()][b.len()]
}

/// Every key `T` reads, dotted: a field whose type is a table (a struct)
/// contributes its own keys; maps, arrays and values are keys themselves.
pub(super) fn keys<T: DeserializeOwned>() -> BTreeSet<String> {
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
