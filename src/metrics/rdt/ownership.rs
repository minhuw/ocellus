use std::ffi::OsStr;
use std::fs::File;
use std::io::{self, Read, Write};
use std::os::fd::AsRawFd;
use std::os::unix::fs::{MetadataExt, OpenOptionsExt};
use std::path::Path;

use nix::errno::Errno;
use nix::fcntl::{AtFlags, OFlag, openat};
use nix::sys::inotify::{AddWatchFlags as Event, InitFlags, Inotify};
use nix::sys::stat::{Mode, fstatat, mkdirat};
use nix::unistd::{UnlinkatFlags, unlinkat};

use super::{
    RESCTRL_RECOVERY, ResctrlMonitorGroup, cpu_lists_overlap, cpus_are_subset, parse_cpu_list,
    resctrl_path,
};

// Each acquisition uses an independent open file description. Closing it
// releases the flock, including on an early return from setup or rejoin.
pub(super) struct ResctrlLock<'a> {
    pub(super) mount_point: &'a Path,
    directory: File,
    #[cfg(test)]
    pub(super) after_mkdir: &'a dyn Fn(&Path),
    #[cfg(test)]
    pub(super) before_assign: &'a dyn Fn(&Path),
    #[cfg(test)]
    pub(super) before_remove: &'a dyn Fn(&Path),
    #[cfg(test)]
    pub(super) before_unlink: &'a dyn Fn(&Path),
    #[cfg(test)]
    pub(super) after_remove: &'a dyn Fn(&Path),
}

fn open_directory(path: &Path) -> io::Result<File> {
    File::options()
        .read(true)
        .custom_flags(nix::libc::O_DIRECTORY | nix::libc::O_NOFOLLOW)
        .open(path)
}

fn verify_identity(directory: &File, path: &Path, kind: &str) -> Result<(), String> {
    let original = directory.metadata().map_err(|error| {
        format!(
            "failed to inspect open {kind} {}: {error}",
            resctrl_path(path)
        )
    })?;
    let current = std::fs::symlink_metadata(path).map_err(|error| {
        format!(
            "{kind} {} disappeared or is inaccessible: {error}",
            resctrl_path(path)
        )
    })?;
    if (original.dev(), original.ino()) != (current.dev(), current.ino()) {
        return Err(format!("{kind} {} was replaced", resctrl_path(path)));
    }
    Ok(())
}

impl<'a> ResctrlLock<'a> {
    pub(super) fn acquire(mount_point: &'a Path) -> Result<Self, String> {
        let path = resctrl_path(mount_point);
        let directory = open_directory(mount_point).map_err(|error| {
            format!("cannot open resctrl mount {path} for locking: {error}; {RESCTRL_RECOVERY}")
        })?;
        directory.try_lock().map_err(|error| {
            format!("cannot acquire exclusive nonblocking flock on resctrl mount {path}: {error}; wait for competing writers to finish; {RESCTRL_RECOVERY}")
        })?;
        verify_identity(&directory, mount_point, "locked resctrl mount")?;
        Ok(Self {
            mount_point,
            directory,
            #[cfg(test)]
            after_mkdir: &|_| {},
            #[cfg(test)]
            before_assign: &|_| {},
            #[cfg(test)]
            before_remove: &|_| {},
            #[cfg(test)]
            before_unlink: &|_| {},
            #[cfg(test)]
            after_remove: &|_| {},
        })
    }

    pub(super) fn watch_parent(&self, path: &Path) -> Result<MonitorParent, String> {
        let parent = path.parent().expect("monitor group has a parent");
        let directory = open_directory(parent).map_err(|error| {
            format!(
                "cannot open {} for {}: {error}",
                resctrl_path(parent),
                resctrl_path(path)
            )
        })?;
        verify_identity(&self.directory, self.mount_point, "locked resctrl mount")?;
        // Watch exactly the parent used by mkdirat/openat or unlinkat, even
        // if a component of its public path is concurrently replaced.
        let events = Inotify::init(InitFlags::IN_NONBLOCK | InitFlags::IN_CLOEXEC)
            .and_then(|events| {
                events.add_watch(
                    format!("/proc/self/fd/{}", directory.as_raw_fd()).as_str(),
                    Event::IN_ONLYDIR
                        | Event::IN_CREATE
                        | Event::IN_DELETE
                        | Event::IN_MOVE
                        | Event::IN_DELETE_SELF
                        | Event::IN_MOVE_SELF,
                )?;
                Ok(events)
            })
            .map_err(|error| {
                format!(
                    "cannot watch {} with inotify for {}: {error}",
                    resctrl_path(parent),
                    resctrl_path(path)
                )
            })?;
        verify_identity(&directory, parent, "monitor parent")?;
        Ok(MonitorParent { directory, events })
    }

    pub(super) fn cleanup(&self, groups: &[ResctrlMonitorGroup]) -> Result<(), String> {
        let mut errors = Vec::new();
        for group in groups.iter().rev() {
            if let Err(error) = self.remove(group) {
                errors.push(format!(
                    "failed to remove {} for CPUs {:?}: {error}",
                    resctrl_path(&group.path),
                    group.cpus
                ));
            }
        }
        if errors.is_empty() {
            Ok(())
        } else {
            Err(format!("resctrl cleanup failed: {}", errors.join("; ")))
        }
    }

    fn remove(&self, group: &ResctrlMonitorGroup) -> Result<(), String> {
        let parent = self.watch_parent(&group.path)?;
        let name = group.path.file_name().unwrap();
        let cpus = group.owned_cpus()?;
        #[cfg(test)]
        (self.before_remove)(&group.path);
        parent.check_events(name, None)?;
        let current = group.owned_cpus()?;
        if current != cpus {
            return Err(format!(
                "CPU assignment changed from {cpus:?} to {current:?} during cleanup"
            ));
        }
        #[cfg(test)]
        {
            group
                .remove_fixture_files()
                .map_err(|error| error.to_string())?;
            (self.before_unlink)(&group.path);
        }

        // Linux has no conditional rmdir. Check the actual unlinkat operand
        // last, then check the event history for races with uncooperative
        // writers. Never retry a removal by name, even after an error.
        let original = group
            .directory
            .metadata()
            .map_err(|error| error.to_string())?;
        let entry = fstatat(&parent.directory, name, AtFlags::AT_SYMLINK_NOFOLLOW)
            .map_err(|error| error.to_string())?;
        if (entry.st_dev, entry.st_ino) != (original.dev(), original.ino()) {
            return Err("monitor group was replaced before removal".into());
        }
        unlinkat(&parent.directory, name, UnlinkatFlags::RemoveDir)
            .map_err(|error| error.to_string())?;
        #[cfg(test)]
        (self.after_remove)(&group.path);
        parent
            .check_events(name, Some(Event::IN_DELETE))
            .map_err(|error| format!("cannot verify removal, name may have been reused: {error}"))
    }
}

pub(super) struct MonitorParent {
    directory: File,
    events: Inotify,
}

impl MonitorParent {
    pub(super) fn mkdir(&self, name: &OsStr) -> io::Result<()> {
        Ok(mkdirat(
            &self.directory,
            name,
            Mode::from_bits_truncate(0o777),
        )?)
    }

    pub(super) fn pin_created(&self, path: &Path) -> Result<File, String> {
        let name = path.file_name().unwrap();
        let directory = openat(
            &self.directory,
            name,
            OFlag::O_RDONLY | OFlag::O_DIRECTORY | OFlag::O_NOFOLLOW | OFlag::O_CLOEXEC,
            Mode::empty(),
        )
        .map(File::from)
        .map_err(|error| error.to_string())?;
        self.check_events(name, Some(Event::IN_CREATE))?;
        verify_identity(&directory, path, "new resctrl monitor group")?;
        Ok(directory)
    }

    // A successful mkdir alone cannot identify the first fd. Require exactly
    // its directory creation and no deletion or move of that name through
    // openat. Also reject unnamed events (overflow, lost watch, parent move).
    fn check_events(&self, name: &OsStr, mut expected: Option<Event>) -> Result<(), String> {
        loop {
            match self.events.read_events() {
                Ok(events) => {
                    for event in events {
                        if event.name.as_deref().is_some_and(|other| other != name) {
                            continue;
                        }
                        if event.name.is_none()
                            || Some(event.mask)
                                != expected.take().map(|mask| mask | Event::IN_ISDIR)
                        {
                            return Err(format!(
                                "ambiguous monitor group identity, possibly replaced, unexpected inotify event {:?}",
                                event.mask
                            ));
                        }
                    }
                }
                Err(Errno::EAGAIN) => {
                    return match expected {
                        Some(mask) => Err(format!("missing inotify event {mask:?}")),
                        None => Ok(()),
                    };
                }
                Err(error) => return Err(format!("cannot read inotify events: {error}")),
            }
        }
    }
}

impl ResctrlMonitorGroup {
    pub(super) fn verify_identity(&self) -> Result<(), String> {
        verify_identity(&self.directory, &self.path, "resctrl monitor group")
    }

    fn open(&self, relative: &Path, flags: OFlag) -> io::Result<File> {
        Ok(openat(
            &self.directory,
            relative,
            flags | OFlag::O_NOFOLLOW | OFlag::O_CLOEXEC,
            Mode::empty(),
        )?
        .into())
    }

    pub(super) fn read_file(&self, relative: &Path) -> io::Result<String> {
        let mut value = String::new();
        self.open(relative, OFlag::O_RDONLY)?
            .read_to_string(&mut value)?;
        Ok(value)
    }

    fn read_cpus(&self, relative: &Path, group_path: &Path) -> Result<Vec<u32>, String> {
        let path = resctrl_path(group_path);
        let value = self
            .read_file(relative)
            .map_err(|error| format!("cannot verify {path}/cpus_list: {error}"))?;
        parse_cpu_list(&value).map_err(|error| format!("failed to parse {path}/cpus_list: {error}"))
    }

    // Writing cpus_list can take CPUs from a sibling even when the control
    // group still lists them. Check both relative to the pinned monitor.
    pub(super) fn assignment_conflicts(&self, cpus: &[u32]) -> Result<Vec<String>, String> {
        self.verify_identity()?;
        let parent = self.path.parent().expect("monitor group has a parent");
        let control = parent.parent().expect("mon_groups has a control group");
        let held = self.read_cpus(Path::new("../../cpus_list"), control)?;
        if !cpus_are_subset(cpus, &held) {
            return Ok(vec![format!(
                "control group {} holds CPUs {held:?}",
                resctrl_path(control)
            )]);
        }
        let entries = std::fs::read_dir(format!("/proc/self/fd/{}/..", self.directory.as_raw_fd()))
            .map_err(|error| format!("failed to read {}: {error}", resctrl_path(parent)))?;
        let mut conflicts = Vec::new();
        for entry in entries {
            let entry = entry.map_err(|error| {
                format!("failed to read {} entry: {error}", resctrl_path(parent))
            })?;
            let name = entry.file_name();
            let path = parent.join(&name);
            if path == self.path {
                continue;
            }
            let held = self.read_cpus(&Path::new("..").join(name).join("cpus_list"), &path)?;
            if cpu_lists_overlap(cpus, &held) {
                conflicts.push(format!("{} holds CPUs {:?}", resctrl_path(&path), held));
            }
        }
        Ok(conflicts)
    }

    pub(super) fn owned_cpus(&self) -> Result<Vec<u32>, String> {
        self.verify_identity()?;
        let path = resctrl_path(&self.path);
        let cpus = self.read_cpus(Path::new("cpus_list"), &self.path)?;
        let tasks = self
            .read_file(Path::new("tasks"))
            .map_err(|error| format!("cannot verify {path}/tasks: {error}"))?
            .split_whitespace()
            .next()
            .is_some();
        if tasks || !cpus_are_subset(&cpus, &self.cpus) {
            return Err(format!(
                "resctrl monitor group {path} has CPUs {cpus:?}, task assignments={tasks}, expected only CPUs {:?}; leaving it untouched",
                self.cpus
            ));
        }
        self.verify_identity()?;
        Ok(cpus)
    }

    pub(super) fn cpu_writer(&self, lock: &ResctrlLock<'_>) -> Result<File, String> {
        verify_identity(&lock.directory, &self.mount_point, "locked resctrl mount")?;
        let writer = self
            .open(Path::new("cpus_list"), OFlag::O_WRONLY)
            .map_err(|error| {
                format!(
                    "cannot open {}/cpus_list for assignment: {error}",
                    resctrl_path(&self.path)
                )
            })?;
        self.owned_cpus()?;
        Ok(writer)
    }

    // Ordinary directories lack resctrl's kernel-provided files. Simulate
    // them only through the verified fd, never by following the public name.
    #[cfg(test)]
    pub(super) fn create_fixture_files(&self) -> io::Result<()> {
        for file in ["cpus_list", "tasks"] {
            let fd = openat(
                &self.directory,
                file,
                OFlag::O_CREAT | OFlag::O_EXCL | OFlag::O_WRONLY,
                Mode::S_IRUSR | Mode::S_IWUSR,
            )?;
            File::from(fd).write_all(b"\n")?;
        }
        Ok(())
    }

    #[cfg(test)]
    fn remove_fixture_files(&self) -> io::Result<()> {
        for file in ["cpus_list", "tasks"] {
            unlinkat(&self.directory, file, UnlinkatFlags::NoRemoveDir)?;
        }
        let mon_data = format!("/proc/self/fd/{}/mon_data", self.directory.as_raw_fd());
        if Path::new(&mon_data).try_exists()? {
            std::fs::remove_dir_all(mon_data)?;
        }
        Ok(())
    }
}

pub(super) fn write_cpu_list(file: &mut File, cpus: &str) -> io::Result<()> {
    file.write_all(cpus.as_bytes())
}
