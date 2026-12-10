//! Which feed the output overlay shows.

#[derive(Clone, Debug, Default, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub enum OutputTarget {
    #[default]
    Attention,
    Activity,
    Selected,
    Slot(String),
}
