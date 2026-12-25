//! Tells people apart, so that nobody can take all of what they share.

/// Whose page or connection it is. Not an address, because everyone on a plane may share one.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub(crate) enum Owner {
    /// The hash of a pass, which covers all of its carriers.
    Pass(String),
    /// The id of a paired device.
    Device(String),
    /// A session of someone with the operator's own token or certificate, who can open as many
    /// sessions as they like. So a limit does not hold them back.
    Session(u64),
    /// A sister relay, on behalf of its devices.
    Sister,
    /// Everyone who reads on the website, without a pass or a device. Together they get what one
    /// person gets, because they can't be told apart for certain.
    Visitors,
}

impl Owner {
    /// The same for everything one person does. Everyone with the operator's token counts as one.
    /// `None` for a sister relay and for
    /// visitors, who are many people.
    pub(crate) fn person(&self) -> Option<String> {
        match self {
            Self::Pass(hash) => Some(format!("pass:{hash}")),
            Self::Device(id) => Some(format!("device:{id}")),
            Self::Session(_) => Some("operator".to_string()),
            Self::Sister | Self::Visitors => None,
        }
    }
}
