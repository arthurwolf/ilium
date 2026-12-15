//! Which host processes the detection loop's sysinfo table must read.
//!
//! Agent identification only ever walks *down* from a pane's root process
//! through parent links (`ilium_detect::identify_agent_with_extra_excluding`,
//! `agent_launcher_ancestors`, session discovery on the matched PID). A
//! process that no pane root reaches through parent links can never be
//! selected, so reading its `status` and `cmdline` into the sysinfo table is
//! wasted work. On a workstation with dozens of panes, that was almost every
//! process: about 2,000 distinct host processes read in 35 s for 39 pane
//! processes, plus a whole-host sysinfo pass every minute.
//!
//! This index keeps one cheap fact per live host process, its parent PID
//! (one `stat` read when the process is first listed, see
//! `ilium_platform::process_facts::read_process_parent`), and from it decides
//! which PIDs sysinfo must read: the descendants of every pane root, plus
//! what is needed to keep the table itself correct (removing exited PIDs,
//! replacing reused ones). Because the descendant set is recomputed from the
//! parent map on every refresh, a pane registered after its shell was first
//! listed still gets its whole tree read.
//!
//! Session ID, controlling terminal or environment matching is deliberately
//! not used to widen the set: identification never consults them, so a
//! process outside every pane's parent tree (for example a daemon that double
//! forked and was reparented to init) is unreachable for identification with
//! or without being in the table. The index loses nothing the walk could find.

use std::collections::{HashMap, HashSet};

use ilium_platform::process_facts::ProcessParentRead;

/// One listed host process.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct HostProcessEntry {
    /// Instance token from `ilium_platform::process_info::live_process_instances`.
    instance: u64,
    /// Parent PID as last read; `None` when the read failed for a reason other
    /// than exit, in which case the process is handed to sysinfo (fail open).
    parent: Option<u32>,
}

/// Every live host process with its instance token and parent, as of the last
/// refresh. Owned by the detection loop's cached process table.
#[derive(Clone, Debug, Default)]
pub(crate) struct HostProcessIndex {
    entries: HashMap<u32, HostProcessEntry>,
}

/// What one refresh read, to plan the sysinfo pass from.
#[derive(Debug, Default)]
pub(crate) struct ListingUpdate {
    /// PIDs whose parent was read this refresh (new or reused PIDs; every
    /// listed PID on a full refresh).
    read: HashSet<u32>,
}

impl HostProcessIndex {
    pub(crate) fn clear(&mut self) {
        self.entries.clear();
    }

    #[cfg(test)]
    pub(crate) fn len(&self) -> usize {
        self.entries.len()
    }

    /// PIDs whose parent must be read for this `listing`: on a full refresh
    /// every listed PID (repairing parents changed by reparenting), otherwise
    /// only PIDs that are new or whose instance token changed.
    pub(crate) fn processes_to_read(&self, listing: &HashMap<u32, u64>, full: bool) -> Vec<u32> {
        let mut process_ids: Vec<u32> = listing
            .iter()
            .filter(|(process_id, instance)| {
                full || self
                    .entries
                    .get(*process_id)
                    .is_none_or(|entry| entry.instance != **instance)
            })
            .map(|(process_id, _)| *process_id)
            .collect();
        process_ids.sort_unstable();
        process_ids
    }

    /// Replaces the index with `listing`, taking parents from `reads` where
    /// given and keeping the previous parent of every unchanged process. A
    /// process that vanished before its read is dropped, as if unlisted.
    pub(crate) fn apply_listing(
        &mut self,
        listing: &HashMap<u32, u64>,
        reads: impl IntoIterator<Item = (u32, ProcessParentRead)>,
    ) -> ListingUpdate {
        let reads: HashMap<u32, ProcessParentRead> = reads.into_iter().collect();
        let mut entries = HashMap::with_capacity(listing.len());
        for (process_id, instance) in listing {
            let parent = match reads.get(process_id) {
                Some(ProcessParentRead::Parent(parent)) => Some(*parent),
                Some(ProcessParentRead::Unknown) => None,
                Some(ProcessParentRead::Gone) => continue,
                None => match self.entries.get(process_id) {
                    Some(entry) if entry.instance == *instance => entry.parent,
                    // Unread and unknown to the index: no parent evidence.
                    _ => None,
                },
            };
            entries.insert(
                *process_id,
                HostProcessEntry {
                    instance: *instance,
                    parent,
                },
            );
        }
        self.entries = entries;
        ListingUpdate {
            read: reads.into_keys().collect(),
        }
    }

    /// Records the parent sysinfo just read for a process in the table, so
    /// the index follows reparenting inside the panes' trees between full
    /// refreshes (sysinfo re-reads those subtrees on every scoped refresh).
    pub(crate) fn record_parent(&mut self, process_id: u32, parent: u32) {
        if let Some(entry) = self.entries.get_mut(&process_id) {
            entry.parent = Some(parent);
        }
    }

    /// Every listed process reachable from `roots` through parent links,
    /// roots included (even when a root is not listed).
    pub(crate) fn pane_tree_processes(&self, roots: &[u32]) -> HashSet<u32> {
        let mut children: HashMap<u32, Vec<u32>> = HashMap::new();
        for (process_id, entry) in &self.entries {
            if let Some(parent) = entry.parent {
                children.entry(parent).or_default().push(*process_id);
            }
        }
        let mut reached: HashSet<u32> = roots.iter().copied().collect();
        let mut frontier: Vec<u32> = reached.iter().copied().collect();
        while let Some(process_id) = frontier.pop() {
            for child in children.get(&process_id).into_iter().flatten() {
                if reached.insert(*child) {
                    frontier.push(*child);
                }
            }
        }
        reached
    }

    /// Which PIDs the sysinfo table must (re-)read after `update`.
    ///
    /// - table PIDs no longer listed: sysinfo removes a PID only when it is
    ///   asked about it and finds it gone;
    /// - table PIDs read this refresh: a reused PID must replace the old
    ///   process's entry even if the new one is outside every pane, and a
    ///   full refresh re-reads the whole table;
    /// - pane-tree processes the table lacks, or read this refresh (new
    ///   processes in a pane, or every pane process on a full refresh);
    /// - processes read this refresh whose parent could not be read;
    /// - `subtree_process_ids`, the scoped panes' own subtrees per the table,
    ///   which are always re-read (in-place exec, reparenting).
    pub(crate) fn plan_table_refresh(
        &self,
        update: &ListingUpdate,
        table_process_ids: impl IntoIterator<Item = u32>,
        pane_roots: &[u32],
        subtree_process_ids: impl IntoIterator<Item = u32>,
    ) -> Vec<u32> {
        let table: HashSet<u32> = table_process_ids.into_iter().collect();
        let pane_tree = self.pane_tree_processes(pane_roots);
        let mut process_ids: Vec<u32> = table
            .iter()
            .copied()
            .filter(|process_id| {
                !self.entries.contains_key(process_id) || update.read.contains(process_id)
            })
            .collect();
        process_ids.extend(
            pane_tree.iter().copied().filter(|process_id| {
                !table.contains(process_id) || update.read.contains(process_id)
            }),
        );
        process_ids.extend(update.read.iter().copied().filter(|process_id| {
            self.entries
                .get(process_id)
                .is_some_and(|entry| entry.parent.is_none())
        }));
        process_ids.extend(subtree_process_ids);
        process_ids.sort_unstable();
        process_ids.dedup();
        process_ids
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn listing(pairs: &[(u32, u64)]) -> HashMap<u32, u64> {
        pairs.iter().copied().collect()
    }

    /// Host: init(1) -> server(10) -> pane shell(20) -> agent(30) -> helper(31),
    /// plus an unrelated desktop tree init(1) -> 40 -> 41.
    fn host() -> (HostProcessIndex, HashMap<u32, u64>) {
        let host = listing(&[
            (1, 1),
            (10, 10),
            (20, 20),
            (30, 30),
            (31, 31),
            (40, 40),
            (41, 41),
        ]);
        let mut index = HostProcessIndex::default();
        let reads = [
            (1, ProcessParentRead::Parent(0)),
            (10, ProcessParentRead::Parent(1)),
            (20, ProcessParentRead::Parent(10)),
            (30, ProcessParentRead::Parent(20)),
            (31, ProcessParentRead::Parent(30)),
            (40, ProcessParentRead::Parent(1)),
            (41, ProcessParentRead::Parent(40)),
        ];
        index.apply_listing(&host, reads);
        (index, host)
    }

    #[test]
    fn only_new_or_reused_processes_are_read_between_full_refreshes() {
        let (index, mut host) = host();
        assert!(index.processes_to_read(&host, false).is_empty());
        assert_eq!(index.processes_to_read(&host, true).len(), host.len());
        host.insert(50, 50); // new
        host.insert(41, 99); // reused
        host.remove(&40); // exited
        assert_eq!(index.processes_to_read(&host, false), vec![41, 50]);
    }

    #[test]
    fn the_first_full_refresh_reads_only_pane_trees_into_the_table() {
        let (index, host) = host();
        let update = ListingUpdate {
            read: host.keys().copied().collect(),
        };
        let planned = index.plan_table_refresh(&update, [], &[20], []);
        assert_eq!(planned, vec![20, 30, 31]);
    }

    #[test]
    fn new_host_processes_outside_every_pane_are_not_read() {
        let (mut index, mut host) = host();
        let table = [20, 30, 31];
        host.insert(42, 42); // child of the desktop process 41
        host.insert(32, 32); // new child of the agent
        let update = index.apply_listing(
            &host,
            [
                (42, ProcessParentRead::Parent(41)),
                (32, ProcessParentRead::Parent(30)),
            ],
        );
        assert_eq!(
            index.plan_table_refresh(&update, table, &[20], []),
            vec![32]
        );
    }

    #[test]
    fn a_wrapper_chain_is_followed_to_any_depth() {
        let (mut index, mut host) = host();
        // pane shell 20 -> npx 60 -> node 61 -> sh -c 62 -> setsid 63 -> claude 64,
        // all first seen in the same listing.
        for process_id in 60..=64 {
            host.insert(process_id, u64::from(process_id));
        }
        let update = index.apply_listing(
            &host,
            [
                (60, ProcessParentRead::Parent(20)),
                (61, ProcessParentRead::Parent(60)),
                (62, ProcessParentRead::Parent(61)),
                (63, ProcessParentRead::Parent(62)),
                (64, ProcessParentRead::Parent(63)),
            ],
        );
        assert_eq!(
            index.plan_table_refresh(&update, [20, 30, 31], &[20], []),
            vec![60, 61, 62, 63, 64]
        );
    }

    #[test]
    fn a_pane_registered_after_its_tree_was_listed_is_read_in_full() {
        let (index, _) = host();
        // Nothing new was read, but the table lacks the pane's tree.
        let update = ListingUpdate::default();
        assert_eq!(
            index.plan_table_refresh(&update, [], &[20], []),
            vec![20, 30, 31]
        );
    }

    #[test]
    fn exited_and_reused_table_entries_are_always_refreshed() {
        let (mut index, mut host) = host();
        let table = [20, 30, 31];
        host.remove(&31); // exited
        host.insert(30, 300); // reused by a process outside the pane
        let update = index.apply_listing(&host, [(30, ProcessParentRead::Parent(40))]);
        assert_eq!(
            index.plan_table_refresh(&update, table, &[20], []),
            vec![30, 31]
        );
    }

    #[test]
    fn unreadable_new_processes_fail_open_and_vanished_ones_are_dropped() {
        let (mut index, mut host) = host();
        host.insert(70, 70);
        host.insert(71, 71);
        let update = index.apply_listing(
            &host,
            [
                (70, ProcessParentRead::Unknown),
                (71, ProcessParentRead::Gone),
            ],
        );
        assert_eq!(index.len(), host.len() - 1);
        assert_eq!(
            index.plan_table_refresh(&update, [20, 30, 31], &[20], []),
            vec![70]
        );
    }

    #[test]
    fn a_full_refresh_re_reads_the_table_and_follows_reparenting() {
        let (mut index, host) = host();
        // The agent's helper was reparented out of the pane to init.
        let reads: Vec<(u32, ProcessParentRead)> = host
            .keys()
            .map(|process_id| {
                let parent = match *process_id {
                    1 => 0,
                    10 | 40 | 31 => 1,
                    20 => 10,
                    30 => 20,
                    41 => 40,
                    _ => unreachable!(),
                };
                (*process_id, ProcessParentRead::Parent(parent))
            })
            .collect();
        let update = index.apply_listing(&host, reads);
        assert!(!index.pane_tree_processes(&[20]).contains(&31));
        // Table entries are re-read (31's stale parent is repaired), and no
        // non-pane process outside the table is.
        assert_eq!(
            index.plan_table_refresh(&update, [20, 30, 31], &[20], []),
            vec![20, 30, 31]
        );
    }

    #[test]
    fn scoped_subtrees_and_sysinfo_parents_are_honoured() {
        let (mut index, host) = host();
        let update = index.apply_listing(&host, []);
        assert_eq!(
            index.plan_table_refresh(&update, [20, 30, 31], &[20], [20, 30, 31]),
            vec![20, 30, 31]
        );
        // sysinfo saw 31 move under 41: it leaves the pane tree.
        index.record_parent(31, 41);
        assert!(!index.pane_tree_processes(&[20]).contains(&31));
    }
}
