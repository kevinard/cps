use std::collections::{BTreeMap, BTreeSet};

use anyhow::Result;

use super::{Action, Entry, Manifest, PAIRS, Policy, Reason, records::merge_record_file};
use crate::{
    image::{Managed, accounts::Accounts},
    model::Node,
};

/// Decide what to do with each path the administrator changed since the base.
pub(super) fn plan(
    base: &Manifest,
    ours: &Manifest,
    theirs: &Manifest,
    policy: &Policy<'_>,
) -> Result<BTreeMap<String, Action>> {
    let opaque: Vec<&String> = base
        .opaque
        .iter()
        .chain(&ours.opaque)
        .chain(&theirs.opaque)
        .collect();
    let paths: BTreeSet<&String> = base
        .entries
        .keys()
        .chain(ours.entries.keys())
        .chain(theirs.entries.keys())
        .collect();
    let mut actions = BTreeMap::new();
    for path in paths {
        let (b, o, t) = (
            base.entries.get(path),
            ours.entries.get(path),
            theirs.entries.get(path),
        );
        if o == b || o == t {
            continue;
        }
        if opaque.contains(&path) {
            actions.insert(path.clone(), Action::Keep(Reason::Opaque));
            continue;
        }
        if opaque
            .iter()
            .any(|top| path.starts_with(&format!("{top}/")))
        {
            continue;
        }
        let action = if crate::triggers::generated(&policy.generated, path) {
            Action::Keep(Reason::Generated)
        } else if let Some(managed) = policy.paths.get(path.as_str()) {
            if !acceptable(o, managed, policy.accounts) {
                if o.is_some() {
                    Action::Conflict(Reason::Drift)
                } else {
                    Action::Keep(Reason::RemovedManaged)
                }
            } else if t == b {
                Action::Take
            } else if let Some((content, running_metadata)) =
                merge_record_file(path, base, ours, theirs)?
            {
                Action::Records {
                    content,
                    running_metadata,
                }
            } else if managed.preserve && matches_node(t, &managed.node, policy.accounts) {
                Action::ConfigUpdate
            } else {
                Action::Conflict(Reason::BothChanged)
            }
        } else if t == b {
            Action::Take
        } else if let Some((content, running_metadata)) =
            merge_record_file(path, base, ours, theirs)?
        {
            Action::Records {
                content,
                running_metadata,
            }
        } else {
            Action::Conflict(Reason::BothChanged)
        };
        actions.insert(path.clone(), action);
    }
    for (left, right) in PAIRS {
        for (this, other) in [(left, right), (right, left)] {
            let keeps_update = matches!(
                actions.get(other),
                Some(Action::Conflict(_) | Action::Keep(_))
            );
            let applies_running = matches!(
                actions.get(this),
                Some(Action::Take | Action::Records { .. } | Action::ConfigUpdate)
            );
            if keeps_update && applies_running {
                actions.insert(this.to_owned(), Action::Conflict(Reason::Paired));
            }
        }
    }
    Ok(actions)
}

/// Whether the trial's package state accepts the running version of a managed path.
///
/// Preserved files accept any contents with the manifest's metadata. A
/// directory that packages only create implicitly accepts any metadata, as
/// verification does. Other paths must match their manifest exactly.
fn acceptable(ours: Option<&Entry>, managed: &Managed, accounts: &Accounts) -> bool {
    match (ours, &managed.node) {
        (Some(Entry::Dir { .. }), _) if managed.implicit => true,
        (
            Some(Entry::File {
                mode,
                uid,
                gid,
                xattrs,
                ..
            }),
            node @ Node::File {
                mode: expected_mode,
                capabilities: None,
                ..
            },
        ) if managed.preserve => {
            mode == expected_mode
                && owned_as(node, accounts, *uid, *gid)
                && !xattrs.contains_key("security.capability")
        }
        (Some(entry), node) => matches_node(Some(entry), node, accounts),
        (None, _) => false,
    }
}

/// Whether a node's owner and group names resolve to these IDs.
fn owned_as(node: &Node, accounts: &Accounts, uid: u32, gid: u32) -> bool {
    node.ownership()
        .and_then(|(owner, group)| accounts.ids(owner, group).ok())
        == Some((uid, gid))
}

fn matches_node(entry: Option<&Entry>, node: &Node, accounts: &Accounts) -> bool {
    match (entry, node) {
        (
            Some(Entry::File {
                mode,
                uid,
                gid,
                size,
                sha256,
                xattrs,
            }),
            Node::File {
                mode: m,
                size: s,
                sha256: h,
                capabilities: None,
                ..
            },
        ) => {
            (mode, size, sha256) == (m, s, h)
                && owned_as(node, accounts, *uid, *gid)
                && !xattrs.contains_key("security.capability")
        }
        (Some(Entry::Dir { mode, uid, gid, .. }), Node::Dir { mode: m, .. }) => {
            mode == m && owned_as(node, accounts, *uid, *gid)
        }
        (
            Some(Entry::Symlink {
                target, uid, gid, ..
            }),
            Node::Symlink { target: t, .. },
        ) => target == t && owned_as(node, accounts, *uid, *gid),
        _ => false,
    }
}
