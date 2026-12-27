//! Which files of a content store one program put there ([`Written`]), so that a program that
//! shares its store with others can tell its own files from theirs before it deletes one.

use std::collections::{BTreeMap, BTreeSet};
use std::fs::{self, File, Metadata, OpenOptions};
use std::io::{self, Write as _};
use std::path::{Path, PathBuf};
use std::sync::{Mutex, MutexGuard, PoisonError};
use std::time::UNIX_EPOCH;

use crate::store::is_sha256_name;

/// The files one program put in a content store ([`crate::store::FsStore::recording`]), each
/// with the modification time it had then. A file is that program's only while the one under
/// its name has that very time: once it is gone, another program may put the same content
/// back, and so the same name, and that file is not this program's.
///
/// They are listed in a file of the program's own, a line each (`<sha256> <nanoseconds since
/// 1970>`), added once the content file is in its place, never before. So whatever goes wrong
/// (a crash in between, a list that is lost or damaged, a store copied without its times)
/// makes one of its files look like another's, and never the other way round. Only two things
/// go the other way. The program drops a damaged file of another's, and ends before it has put
/// a good one there: the one its next start puts there counts as its own. And on a filesystem
/// without hard links, another program puts the same file there between this one's look at the
/// name and its rename: this one's replaces it, and counts as new.
///
/// The default is a list in memory alone: what this process puts there, forgotten with it.
#[derive(Debug, Default)]
pub struct Written {
    path: Option<PathBuf>,
    files: Mutex<Files>,
}

#[derive(Debug, Default)]
struct Files {
    /// Each file by name, and its modification time in nanoseconds since 1970.
    ours: BTreeMap<String, u128>,
    /// Files of others that this program dropped because they were damaged: a good copy it puts
    /// in the place of one stays theirs, as long as this process runs.
    others: BTreeSet<String>,
    /// The list, open to add to, once something was added.
    log: Option<File>,
    /// Lines in the list that are not empty.
    lines: usize,
    /// Whether a line that could not be added was reported.
    reported: bool,
}

impl Written {
    /// Read the list `path`; absent, nothing was put there yet. A line that says nothing (one
    /// cut short by a crash, say) is passed over. An error when the file is there but cannot be
    /// read: nothing is known to be this program's then, and the file is left as it is.
    pub fn open(path: PathBuf) -> io::Result<Self> {
        let bytes = match fs::read(&path) {
            Ok(bytes) => bytes,
            Err(e) if e.kind() == io::ErrorKind::NotFound => Vec::new(),
            Err(e) => return Err(e),
        };
        let mut files = Files::default();
        for line in bytes.split(|b| *b == b'\n').filter(|l| !l.is_empty()) {
            files.lines += 1;
            if let Some((name, at)) = parse(line) {
                files.ours.insert(name, at);
            }
        }
        Ok(Self {
            path: Some(path),
            files: Mutex::new(files),
        })
    }

    fn lock(&self) -> MutexGuard<'_, Files> {
        self.files.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// Whether the file `name`, which has the metadata `there` now, is one this program put
    /// there.
    #[must_use]
    pub fn is_ours(&self, name: &str, there: &Metadata) -> bool {
        self.lock().is_ours(name, there)
    }

    /// The name of every file on the list, whether or not it is still there.
    #[must_use]
    pub fn names(&self) -> Vec<String> {
        self.lock().ours.keys().cloned().collect()
    }

    /// Put the finished file `tmp` in its place `path`, under the name `name`, and list it when
    /// it is new there or replaces one of this program's. One that another program put there
    /// meanwhile, or that is there damaged, is replaced and stays that program's.
    pub(crate) fn place(&self, name: &str, tmp: &Path, path: &Path) -> io::Result<()> {
        self.place_by(name, tmp, path, |tmp, path| fs::hard_link(tmp, path))
    }

    /// [`Written::place`], with `link` to make the hard link.
    fn place_by(
        &self,
        name: &str,
        tmp: &Path,
        path: &Path,
        mut link: impl FnMut(&Path, &Path) -> io::Result<()>,
    ) -> io::Result<()> {
        let mut files = self.lock();
        let at = modified(&fs::symlink_metadata(tmp)?);
        let mut again = 5;
        let ours = loop {
            // A hard link never replaces a file, so it tells whether this one is new.
            let Err(refused) = link(tmp, path) else {
                let _ = fs::remove_file(tmp);
                break true;
            };
            let in_the_way = refused.kind() == io::ErrorKind::AlreadyExists;
            let ours = match fs::symlink_metadata(path) {
                Ok(there) => files.is_ours(name, &there),
                // Another program dropped the one in the way, and may put its own there next:
                // only a link tells which of the two is there first.
                Err(e) if in_the_way && e.kind() == io::ErrorKind::NotFound && again > 0 => {
                    again -= 1;
                    continue;
                }
                // New, as far as a filesystem without hard links lets it be told.
                Err(e) => !in_the_way && e.kind() == io::ErrorKind::NotFound,
            };
            fs::rename(tmp, path)?;
            break ours;
        };
        if let Some(at) = at
            && ours
            && !files.others.contains(name)
        {
            files.add(self.path.as_deref(), name, at);
        }
        Ok(())
    }

    /// The file `name` at `path` is about to be dropped because it is damaged: when it is not
    /// this program's, neither is the copy put in its place.
    pub(crate) fn dropping(&self, name: &str, path: &Path) {
        let mut files = self.lock();
        if fs::symlink_metadata(path).is_ok_and(|there| !files.is_ours(name, &there)) {
            files.others.insert(name.to_owned());
        }
    }

    /// Forget each file that is no longer in the store's directory `dir` as this program put it
    /// there, then write the list anew with `save` (the file's path, its bytes: atomically) if
    /// that makes it shorter. An error when it could not be written: it still says more than it
    /// needs to, and what it says too much names no file.
    pub fn compact(
        &self,
        dir: &Path,
        save: impl FnOnce(&Path, &[u8]) -> io::Result<()>,
    ) -> io::Result<()> {
        let mut files = self.lock();
        files
            .ours
            .retain(|name, at| match fs::symlink_metadata(dir.join(name)) {
                Ok(there) => modified(&there) == Some(*at),
                Err(e) => e.kind() != io::ErrorKind::NotFound,
            });
        let Some(path) = &self.path else {
            return Ok(());
        };
        if files.lines == files.ours.len() {
            return Ok(());
        }
        let mut text = String::new();
        for (name, at) in &files.ours {
            text.push_str(&line(name, *at));
        }
        // The next line is added to the new file, not to the one it replaces.
        files.log = None;
        save(path, text.as_bytes())?;
        files.lines = files.ours.len();
        Ok(())
    }
}

impl Files {
    fn is_ours(&self, name: &str, there: &Metadata) -> bool {
        self.ours
            .get(name)
            .is_some_and(|at| modified(there) == Some(*at))
    }

    /// List `name`, put in place with the time `at`. When the line cannot be written, this
    /// process still knows the file for its own; the next one will not.
    fn add(&mut self, path: Option<&Path>, name: &str, at: u128) {
        self.ours.insert(name.to_owned(), at);
        let Some(path) = path else {
            return;
        };
        self.lines += 1;
        if let Err(e) = self.append(path, &line(name, at)) {
            self.log = None;
            if !self.reported {
                self.reported = true;
                eprintln!(
                    "nfx: {}: {e}: files put in the store from here on may not be known for \
                     this program's own at its next start",
                    path.display()
                );
            }
        }
    }

    fn append(&mut self, path: &Path, line: &str) -> io::Result<()> {
        let log = match &mut self.log {
            Some(log) => log,
            None => self.log.insert(open_log(path)?),
        };
        log.write_all(line.as_bytes())
    }
}

/// Open the list `path` to add to it, made when it is missing. It says what was watched, so it
/// is its owner's alone. A last line cut short is ended first, so that it spoils no other.
fn open_log(path: &Path) -> io::Result<File> {
    let mut options = OpenOptions::new();
    options.append(true).create(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt as _;
        options.mode(0o600);
    }
    let mut log = options.open(path)?;
    // Whatever the umask left of the mode it was made with.
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt as _;
        log.set_permissions(fs::Permissions::from_mode(0o600))?;
    }
    if log.metadata()?.len() > 0 {
        log.write_all(b"\n")?;
    }
    Ok(log)
}

fn line(name: &str, at: u128) -> String {
    format!("{name} {at}\n")
}

fn parse(line: &[u8]) -> Option<(String, u128)> {
    let (name, at) = std::str::from_utf8(line).ok()?.split_once(' ')?;
    let at = at.parse().ok()?;
    is_sha256_name(name).then(|| (name.to_owned(), at))
}

/// A file's modification time, in nanoseconds since 1970: `None` before that, or where the
/// system has none.
fn modified(there: &Metadata) -> Option<u128> {
    let at = there.modified().ok()?.duration_since(UNIX_EPOCH).ok()?;
    Some(at.as_nanos())
}

#[cfg(test)]
mod tests {
    #![allow(clippy::unwrap_used)]

    use std::sync::Arc;
    use std::time::{Duration, SystemTime};

    use super::*;
    use crate::store::{ContentStore as _, FsStore};

    fn tmp(name: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!("nfx-written-{name}-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        dir
    }

    /// The store `dir/store`, noting what it puts there in `dir/list`, as one start of a
    /// program opens it.
    fn recording(dir: &Path) -> FsStore {
        let written = Written::open(dir.join("list")).unwrap();
        FsStore::open(dir.join("store"))
            .unwrap()
            .recording(Arc::new(written))
    }

    /// Give a file a time of its own, as one written later has.
    fn age(store: &FsStore, name: &str) {
        let file = File::options()
            .write(true)
            .open(store.dir().join(name))
            .unwrap();
        file.set_modified(SystemTime::now() + Duration::from_secs(5))
            .unwrap();
    }

    fn lines(dir: &Path) -> usize {
        let text = fs::read_to_string(dir.join("list")).unwrap_or_default();
        text.lines().filter(|l| !l.is_empty()).count()
    }

    #[test]
    fn a_file_is_ours_only_as_we_put_it_there() {
        let dir = tmp("ours");
        let other = FsStore::open(dir.join("store")).unwrap();
        let theirs = other.put(b"put there by another program").unwrap();
        let store = recording(&dir);
        let ours = store.put(b"put there by this one").unwrap();
        // There already: nothing is written, and it stays the other's.
        assert_eq!(store.put(b"put there by another program").unwrap(), theirs);
        assert!(store.wrote(&ours) && !store.wrote(&theirs));
        assert!(!other.wrote(&ours), "a store that keeps no list knows none");

        // The next start knows it too.
        let again = recording(&dir);
        assert!(again.wrote(&ours) && !again.wrote(&theirs));

        // Gone, and put back by the other program: the same name and content, not our file.
        fs::remove_file(store.dir().join(&ours)).unwrap();
        assert!(!store.wrote(&ours));
        other.put(b"put there by this one").unwrap();
        age(&other, &ours);
        assert!(!store.wrote(&ours) && !recording(&dir).wrote(&ours));
        let _ = fs::remove_dir_all(&dir);
    }

    /// Two programs write one file at once, each having found it missing: the second replaces
    /// the first's, and whichever way round, it is not taken for this program's.
    #[test]
    fn a_file_another_program_wrote_at_the_same_time_is_not_ours() {
        let dir = tmp("race");
        let other = FsStore::open(dir.join("store")).unwrap();
        let store = recording(&dir);
        let name = |b: &[u8]| hex::encode(nfx_proto::sha256(b));
        // The other was first.
        let a = name(b"a");
        other.raw_write(&a, b"a").unwrap();
        age(&other, &a);
        store.raw_write(&a, b"a").unwrap();
        assert!(!store.wrote(&a) && store.get(&a).is_ok());
        // This one was first.
        let b = name(b"b");
        store.raw_write(&b, b"b").unwrap();
        assert!(store.wrote(&b));
        other.raw_write(&b, b"b").unwrap();
        age(&other, &b);
        assert!(!store.wrote(&b) && store.get(&b).is_ok());
        let _ = fs::remove_dir_all(&dir);
    }

    /// Two programs put a damaged file right at once. The other drops it as this one finds it
    /// in the way, and has its own there before this one tries again: the file is not ours. One
    /// that is in the way of every link and never there to look at is not ours either; one that
    /// looks new on a filesystem without hard links is, for want of a better way to tell there.
    #[test]
    fn a_file_put_there_as_the_one_in_the_way_was_dropped_is_not_ours() {
        let dir = tmp("dropped");
        let other = FsStore::open(dir.join("store")).unwrap();
        let store = recording(&dir);
        let bytes = b"put right by both";
        let name = hex::encode(nfx_proto::sha256(bytes));
        let path = store.dir().join(&name);
        let place = |link: &mut dyn FnMut(&Path, &Path) -> io::Result<()>| {
            let _ = fs::remove_file(&path);
            fs::write(dir.join("new"), bytes).unwrap();
            let written = store.written().unwrap();
            written
                .place_by(&name, &dir.join("new"), &path, link)
                .unwrap();
            assert!(store.get(&name).is_ok() && !dir.join("new").exists());
            store.wrote(&name)
        };
        let in_the_way = || Err(io::ErrorKind::AlreadyExists.into());

        let mut links = 0;
        let ours = place(&mut |new, there| {
            links += 1;
            if links == 1 {
                return in_the_way();
            }
            other.raw_write(&name, bytes).unwrap();
            fs::hard_link(new, there)
        });
        assert_eq!((links, ours), (2, false));
        assert!(!place(&mut |_, _| in_the_way()));
        assert!(place(&mut |_, _| Err(
            io::ErrorKind::PermissionDenied.into()
        )));
        let _ = fs::remove_dir_all(&dir);
    }

    /// A damaged file is dropped and put there anew: whose it was, it stays.
    #[test]
    fn a_damaged_file_put_right_stays_whose_it_was() {
        let dir = tmp("damaged");
        let other = FsStore::open(dir.join("store")).unwrap();
        let theirs = other.put(b"theirs").unwrap();
        let store = recording(&dir);
        let ours = store.put(b"ours").unwrap();
        // Damaged on disk: its time is as it was.
        let rot = |name: &str| {
            let path = store.dir().join(name);
            let at = fs::metadata(&path).unwrap().modified().unwrap();
            fs::write(&path, b"rotted").unwrap();
            let file = File::options().write(true).open(&path).unwrap();
            file.set_modified(at).unwrap();
            assert!(store.get(name).is_err());
        };
        for (name, bytes, mine) in [(&theirs, &b"theirs"[..], false), (&ours, b"ours", true)] {
            // Written over it, and once more after it was dropped.
            rot(name);
            store.put(bytes).unwrap();
            assert!(store.get(name).is_ok() && store.wrote(name) == mine);
            rot(name);
            store.remove(name).unwrap();
            store.put(bytes).unwrap();
            assert!(store.get(name).is_ok() && store.wrote(name) == mine);
        }
        let _ = fs::remove_dir_all(&dir);
    }

    /// A line cut short names nothing, and the line after it is whole. A list that is lost
    /// names nothing either; one that cannot be read is an error, never an empty one.
    #[test]
    fn a_damaged_list_only_ever_forgets() {
        let dir = tmp("torn");
        let store = recording(&dir);
        let first = store.put(b"first").unwrap();
        let second = store.put(b"second").unwrap();
        let list = fs::read(dir.join("list")).unwrap();
        fs::write(dir.join("list"), &list[..list.len() - 4]).unwrap();

        let store = recording(&dir);
        assert!(store.wrote(&first) && !store.wrote(&second), "cut short");
        let third = store.put(b"third").unwrap();
        let store = recording(&dir);
        assert!(store.wrote(&first) && store.wrote(&third));

        fs::write(dir.join("list"), b"\xff\xfe nonsense\n\n x\n").unwrap();
        assert!(recording(&dir).written().unwrap().names().is_empty());
        fs::remove_file(dir.join("list")).unwrap();
        assert!(!recording(&dir).wrote(&first));
        fs::create_dir(dir.join("list")).unwrap();
        assert!(Written::open(dir.join("list")).is_err());
        let _ = fs::remove_dir_all(&dir);
    }

    /// The list is written anew without the files that are gone or are another program's now,
    /// only when there are some, and goes on from there. One that cannot be written fails no
    /// write to the store.
    #[test]
    fn a_list_is_shortened_and_goes_on() {
        let dir = tmp("compact");
        let store = recording(&dir);
        let (gone, stays) = (store.put(b"gone").unwrap(), store.put(b"stays").unwrap());
        let written = store.written().unwrap().clone();
        let never = |_: &Path, _: &[u8]| -> io::Result<()> { panic!("nothing to leave out") };
        written.compact(store.dir(), never).unwrap();
        fs::remove_file(store.dir().join(&gone)).unwrap();
        written
            .compact(store.dir(), |path, bytes| {
                fs::write(path.with_extension("new"), bytes)?;
                fs::rename(path.with_extension("new"), path)
            })
            .unwrap();
        assert_eq!(lines(&dir), 1);
        let later = store.put(b"later").unwrap();
        assert_eq!(lines(&dir), 2, "added to the new list");
        let again = recording(&dir);
        assert!(again.wrote(&stays) && again.wrote(&later) && !again.wrote(&gone));

        // A list that cannot be written: the file is stored all the same, and known until the
        // program ends.
        let written = Written::open(dir.join("no such directory").join("list")).unwrap();
        let store = FsStore::open(dir.join("store"))
            .unwrap()
            .recording(Arc::new(written));
        let unlisted = store.put(b"unlisted").unwrap();
        assert!(store.get(&unlisted).is_ok() && store.wrote(&unlisted));
        assert!(!recording(&dir).wrote(&unlisted));
        let _ = fs::remove_dir_all(&dir);
    }

    #[cfg(unix)]
    #[test]
    fn the_list_is_its_owner_s_alone_and_no_temporary_file_stays() {
        use std::os::unix::fs::PermissionsExt as _;
        let dir = tmp("mode");
        let store = recording(&dir);
        store.put(b"one").unwrap();
        store.put(b"two").unwrap();
        let mode = fs::metadata(dir.join("list")).unwrap().permissions().mode();
        assert_eq!(mode & 0o777, 0o600);
        assert_eq!(fs::read_dir(store.dir()).unwrap().count(), 2);
        let _ = fs::remove_dir_all(&dir);
    }
}
