//! Match a saved executable name in the capture session. Electron programs
//! frequently render in a child with the same name as their main process.
use super::{Devices, Endpoint};
use crate::platform::windows::process_loopback::Target;
use crate::platform::windows::{Handle, desktop_state, process_loopback};
use anyhow::Result;
use farwing_client_core::features::host::audio::{Application, AudioMode};
use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet};
use windows::Win32::{
    Foundation::ERROR_NO_MORE_FILES,
    Media::Audio::{AudioSessionStateActive, IAudioSessionControl2, IAudioSessionManager2},
    System::{
        Com::CLSCTX_ALL,
        Diagnostics::ToolHelp::{
            CreateToolhelp32Snapshot, PROCESSENTRY32W, Process32FirstW, Process32NextW,
            TH32CS_SNAPPROCESS,
        },
    },
};
use windows::core::Interface;

#[derive(Default)]
struct Processes {
    parents: HashMap<u32, u32>,
    apps: BTreeMap<String, (String, Vec<u32>)>,
}

impl Processes {
    fn read() -> Result<Self> {
        let session = desktop_state::session(std::process::id())?;
        let snapshot = Handle(unsafe { CreateToolhelp32Snapshot(TH32CS_SNAPPROCESS, 0)? });
        let mut entry = PROCESSENTRY32W {
            dwSize: size_of::<PROCESSENTRY32W>() as u32,
            ..Default::default()
        };
        let mut processes = Self::default();
        let mut result = unsafe { Process32FirstW(snapshot.0, &mut entry) };
        while result.is_ok() {
            let pid = entry.th32ProcessID;
            processes.parents.insert(pid, entry.th32ParentProcessID);
            let len = entry
                .szExeFile
                .iter()
                .position(|c| *c == 0)
                .unwrap_or(entry.szExeFile.len());
            let name = String::from_utf16_lossy(&entry.szExeFile[..len]);
            if pid != 0 && !name.is_empty() && desktop_state::session(pid).ok() == Some(session) {
                processes
                    .apps
                    .entry(name.to_ascii_lowercase())
                    .or_insert_with(|| (name, Vec::new()))
                    .1
                    .push(pid);
            }
            result = unsafe { Process32NextW(snapshot.0, &mut entry) };
        }
        if let Err(error) = result
            && error.code() != ERROR_NO_MORE_FILES.to_hresult()
        {
            return Err(error.into());
        }
        Ok(processes)
    }

    /// A helper with a different executable name can sit between two matches.
    fn ancestors(&self, pid: u32) -> impl Iterator<Item = u32> + '_ {
        std::iter::successors(Some(pid), |pid| {
            self.parents.get(pid).copied().filter(|parent| *parent != 0)
        })
        .skip(1)
        .take(self.parents.len())
    }

    fn roots(&self, ids: &[u32]) -> Vec<u32> {
        let mut roots: Vec<_> = ids
            .iter()
            .copied()
            .filter(|&id| !self.ancestors(id).any(|pid| ids.contains(&pid)))
            .collect();
        roots.sort_unstable();
        roots
    }

    fn targets(
        &self,
        mode: AudioMode,
        names: &BTreeSet<String>,
        playing: impl FnOnce() -> Result<HashSet<u32>>,
    ) -> Result<Vec<Target>> {
        let selected: Vec<_> = names
            .iter()
            .filter_map(|name| self.apps.get(name))
            .flat_map(|(_, ids)| ids.iter().copied())
            .collect();
        let roots = self.roots(&selected);
        if mode == AudioMode::Only {
            return Ok(roots.into_iter().map(Target::Only).collect());
        }
        if names.len() == 1
            && let [pid] = roots.as_slice()
        {
            return Ok(vec![Target::AllBut(*pid)]);
        }

        // Adding two "all but" streams brings back both excluded apps.
        // Include only disjoint playing trees in this desktop session. A
        // parent of an excluded app would also pull in its excluded child.
        let playing = playing()?;
        let mut blocked: HashSet<_> = roots.iter().copied().collect();
        for &pid in &roots {
            blocked.extend(self.ancestors(pid));
        }
        let allowed: Vec<_> = self
            .apps
            .values()
            .flat_map(|(_, ids)| ids.iter().copied())
            .filter(|pid| playing.contains(pid) && !blocked.contains(pid))
            .filter(|&pid| !self.ancestors(pid).any(|p| roots.contains(&p)))
            .collect();
        Ok(self.roots(&allowed).into_iter().map(Target::Only).collect())
    }
}

pub(super) fn targets(
    mode: AudioMode,
    names: &BTreeSet<String>,
    devices: &Devices,
) -> Result<Vec<Target>> {
    Processes::read()?.targets(mode, names, || Ok(playing_pids(&devices.list()?)))
}

fn playing_pids(devices: &[Endpoint]) -> HashSet<u32> {
    let mut playing = HashSet::new();
    for endpoint in devices {
        unsafe {
            let Ok(manager) = endpoint
                .device
                .Activate::<IAudioSessionManager2>(CLSCTX_ALL, None)
            else {
                continue;
            };
            let Ok(sessions) = manager.GetSessionEnumerator() else {
                continue;
            };
            for index in 0..sessions.GetCount().unwrap_or(0) {
                if let Ok(control) = sessions.GetSession(index)
                    && control.GetState().ok() == Some(AudioSessionStateActive)
                    && let Ok(control) = control.cast::<IAudioSessionControl2>()
                    && let Ok(pid) = control.GetProcessId()
                {
                    playing.insert(pid);
                }
            }
        }
    }
    playing
}

pub(crate) fn list(devices: &[Endpoint]) -> Result<Option<Vec<Application>>> {
    if !process_loopback::supported() {
        return Ok(None);
    }
    let processes = Processes::read()?;
    let playing = playing_pids(devices);
    let mut apps: Vec<_> = processes
        .apps
        .values()
        .map(|(name, ids)| Application {
            name: name.clone(),
            playing: ids.iter().any(|id| playing.contains(id)),
            multiple: processes.roots(ids).len() > 1,
        })
        .collect();
    apps.sort_by_key(|app| !app.playing);
    Ok(Some(apps))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn desktop() -> Processes {
        Processes {
            parents: HashMap::from([
                (10, 1),
                (100, 10),
                (101, 100),
                (102, 101),
                (103, 100),
                (200, 10),
                (300, 10),
                (301, 300),
                (400, 1),
            ]),
            apps: [
                ("launcher.exe", vec![10]),
                ("voice.exe", vec![102, 100, 200]),
                ("helper.exe", vec![101, 103]),
                ("game.exe", vec![300]),
                ("music.exe", vec![301]),
                ("chat.exe", vec![400]),
            ]
            .into_iter()
            .map(|(name, ids)| (name.into(), (name.into(), ids)))
            .collect(),
        }
    }

    #[test]
    fn only_deduplicates_selected_children_and_follows_independent_instances() -> Result<()> {
        let apps = desktop();
        let names = BTreeSet::from(["voice.exe".into(), "helper.exe".into(), "game.exe".into()]);
        assert_eq!(
            apps.targets(AudioMode::Only, &names, || unreachable!())?,
            [Target::Only(100), Target::Only(200), Target::Only(300)]
        );
        for names in [BTreeSet::new(), BTreeSet::from(["offline.exe".into()])] {
            assert!(
                apps.targets(AudioMode::Only, &names, || unreachable!())?
                    .is_empty()
            );
        }
        Ok(())
    }

    #[test]
    fn exclusion_skips_blocked_trees_and_their_parents_but_keeps_siblings() -> Result<()> {
        let apps = desktop();
        let playing = || {
            Ok(HashSet::from([
                10, 100, 101, 102, 103, 200, 300, 301, 400, 999,
            ]))
        };
        let mut names = BTreeSet::from(["chat.exe".into()]);
        assert_eq!(
            apps.targets(AudioMode::Exclude, &names, || unreachable!())?,
            [Target::AllBut(400)]
        );
        names.insert("voice.exe".into());
        assert_eq!(
            apps.targets(AudioMode::Exclude, &names, playing)?,
            [Target::Only(300)]
        );
        names.remove("chat.exe");
        assert_eq!(
            apps.targets(AudioMode::Exclude, &names, playing)?,
            [Target::Only(300), Target::Only(400)]
        );
        names.insert("music.exe".into());
        assert_eq!(
            apps.targets(AudioMode::Exclude, &names, playing)?,
            [Target::Only(400)]
        );
        Ok(())
    }
}
