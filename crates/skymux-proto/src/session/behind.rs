//! What went out before the link was gone. The other end can't use what came after it, so once a new
//! carrier shows that the link is back, it goes out again before new data.

use std::collections::VecDeque;

use crate::slots::Key;

use super::lane::Lane;
use super::lanes::Lanes;

/// Items that are only on carriers from before the link was gone, oldest first.
#[derive(Default)]
pub(super) struct Behind {
    urgent: VecDeque<Key>,
    rest: VecDeque<Key>,
    outdated: bool,
}

/// Who repeats an item.
pub(super) enum Turn {
    ThisCarrier,
    NewerCarrier,
    Nobody,
}

impl Behind {
    /// Looks through what was sent once, rather than for each piece that goes out. `item` tells the
    /// carriers of an item, and whether a page waits for it.
    pub(super) fn collect<'a>(
        lanes: &Lanes,
        item: impl Fn(Key) -> Option<(&'a [u32], bool)>,
    ) -> Self {
        let is_old = |l: &Lane| lanes.iter().any(|new| new.outlives(l));
        let old: Vec<_> = lanes.iter().filter(|l| is_old(l)).collect();
        let gone = |id: &u32| lanes.get(*id).is_none() || old.iter().any(|l| l.id == *id);
        let mut found: Vec<_> = old
            .iter()
            .flat_map(|l| l.sent.iter())
            .filter_map(|sent| Some((sent.id, item(sent.id)?)))
            .filter(|(_, (on, _))| on.iter().all(gone))
            .map(|(id, (_, urgent))| (id, urgent))
            .collect();
        found.sort_unstable();
        found.dedup();
        let only = |wanted| found.iter().filter(move |f| f.1 == wanted).map(|f| f.0);
        Self {
            urgent: only(true).collect(),
            rest: only(false).collect(),
            outdated: false,
        }
    }

    /// Call it when a carrier opened or stalled. A gap changes many at once.
    pub(super) fn carriers_changed(&mut self) {
        self.outdated = true;
    }

    pub(super) fn is_outdated(&self) -> bool {
        self.outdated
    }

    pub(super) fn queue(&mut self, urgent: bool) -> &mut VecDeque<Key> {
        if urgent {
            &mut self.urgent
        } else {
            &mut self.rest
        }
    }
}

/// Whether `lane` should repeat an item that is `on` these carriers.
pub(super) fn turn(lanes: &Lanes, lane: u32, on: &[u32]) -> Turn {
    let held = || on.iter().filter_map(|l| lanes.get(*l));
    let Some(this) = lanes.get(lane) else {
        return Turn::NewerCarrier;
    };
    if held().all(|l| this.outlives(l)) {
        Turn::ThisCarrier
    } else if held().all(|l| l.stalled) {
        Turn::NewerCarrier
    } else {
        Turn::Nobody
    }
}
