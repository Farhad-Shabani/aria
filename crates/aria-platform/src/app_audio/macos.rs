use std::collections::BTreeMap;
use std::ffi::{OsStr, c_void};
use std::path::{Path, PathBuf};
use std::ptr;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Mutex, MutexGuard, Once, PoisonError};

use aria_primitives::error_chain;
use cidre::{core_audio as ca, os};
use objc2::rc::autoreleasepool;
use objc2_app_kit::NSRunningApplication;
use objc2_core_foundation::{CFBundle, CFString, CFType, CFURL};
use objc2_foundation::{NSBundle, NSString};

mod sleep;

use super::{App, AppAudio, Snapshot, Waker};
use crate::process::{executable, responsible_for};
use crate::system_audio::{Error, OwnPids, Process, native_error};

use sleep::SleepWatch;

/// The system program that carries FaceTime's calls from outside its bundle.
const FACETIME_CARRIER: &str = "com.apple.avconferenced";

/// The system program that plays and records for one app's web pages. Every app
/// that shows them runs its own.
const WEB_CARRIER: &str = "com.apple.WebKit.GPU";

const MAX_NAME: usize = 64;
const MAX_ID: usize = 255;
const MAX_KNOWN: usize = 256;

/// Bundles read so far, so that a look doesn't read them from disk again.
static BUNDLES: Mutex<BTreeMap<PathBuf, App>> = Mutex::new(BTreeMap::new());

/// Whom each web carrier works for, by its Core Audio and process IDs. Kept,
/// so an app doesn't change in the middle of a call.
static WEB_APPS: Mutex<BTreeMap<(u32, i32), App>> = Mutex::new(BTreeMap::new());

/// What each process in use did at the last look, by its Core Audio ID.
static LAST_LOOK: Mutex<BTreeMap<u32, AppAudio>> = Mutex::new(BTreeMap::new());

pub(super) fn in_use() -> Result<Vec<AppAudio>, Error> {
    Ok(snapshot(Process::list()?).apps)
}

fn snapshot(listed: Vec<Process>) -> Snapshot {
    let own = OwnPids::current();
    let answers: Vec<_> = listed
        .into_iter()
        .map(|process| (process.object(), audio_of(process, &own)))
        .collect();
    let mut snapshot = used_now(&mut lock(&LAST_LOOK), answers);
    snapshot.apps = by_app(snapshot.apps);
    snapshot
}

/// A process that can't be read now counts as it did at the `last` look, so an
/// app doesn't seem to end its call.
fn used_now(
    last: &mut BTreeMap<u32, AppAudio>,
    answers: impl IntoIterator<Item = (u32, Result<Option<AppAudio>, Error>)>,
) -> Snapshot {
    let mut is_complete = true;
    *last = answers
        .into_iter()
        .filter_map(|(object, answer)| {
            let audio = readable(answer).unwrap_or_else(|| {
                is_complete = false;
                last.remove(&object)
            })?;
            Some((object, audio))
        })
        .collect();
    Snapshot {
        apps: last.values().cloned().collect(),
        is_complete,
    }
}

fn audio_of(process: Process, own: &OwnPids) -> Result<Option<AppAudio>, Error> {
    if process.is_running()? != Some(true) {
        return Ok(None);
    }
    let (Some(plays), Some(records)) = (process.plays()?, process.records()?) else {
        return Ok(None);
    };
    if !plays && !records {
        return Ok(None);
    }
    Ok(other_app(process, own)?.map(|app| AppAudio {
        app,
        plays,
        records,
    }))
}

/// The [`App::id`] each process belongs to. `None` for one of Aria's own, and
/// for one that can't be read.
pub fn app_ids(processes: &[Process]) -> Vec<Option<String>> {
    let own = OwnPids::current();
    let app_of = |&process| readable(other_app(process, &own)).flatten();
    let apps = processes.iter().map(app_of);
    apps.map(|app| app.map(|app| app.id)).collect()
}

/// Core Audio's IDs for every process of the app with this [`App::id`], idle
/// ones too. Aria's own processes are left out. A process in `named` stays
/// when it can't be read now, since it was the app's before.
pub(crate) fn processes_of(app: &str, named: &[u32]) -> Result<Vec<u32>, Error> {
    let listed = Process::list()?;
    let own = OwnPids::current();
    let apps = listed
        .into_iter()
        .map(|process| (process.object(), other_app(process, &own)));
    Ok(belonging_to(app, named, apps))
}

fn belonging_to(
    app: &str,
    named: &[u32],
    listed: impl IntoIterator<Item = (u32, Result<Option<App>, Error>)>,
) -> Vec<u32> {
    let mut objects: Vec<_> = listed
        .into_iter()
        .filter_map(|(object, other)| {
            let belongs = match readable(other) {
                Some(other) => other.is_some_and(|other| other.id == app),
                None => named.contains(&object),
            };
            belongs.then_some(object)
        })
        .collect();
    objects.sort_unstable();
    objects
}

/// None for a process that answers with an error: it must not hide the others.
fn readable<T>(answer: Result<T, Error>) -> Option<T> {
    static WARNING: Once = Once::new();
    answer
        .inspect_err(|error| {
            WARNING.call_once(|| {
                tracing::warn!(error = %error_chain(error), "could not read how a process uses audio");
            });
        })
        .ok()
}

fn by_app(mut used: Vec<AppAudio>) -> Vec<AppAudio> {
    used.sort_by(|one, other| one.app.id.cmp(&other.app.id));
    used.dedup_by(|next, kept| {
        let is_same = next.app.id == kept.app.id;
        if is_same {
            kept.plays |= next.plays;
            kept.records |= next.records;
        }
        is_same
    });
    used
}

fn other_app(process: Process, own: &OwnPids) -> Result<Option<App>, Error> {
    let Some(pid) = process.pid()?.filter(|&pid| !own.contains(pid)) else {
        return Ok(None);
    };
    let Some(executable) = executable(pid) else {
        return Ok(None);
    };
    let app = match bundle_of(&executable) {
        Some(bundle) => Some(bundled(bundle)),
        None => process.bundle_id()?.map(|bundle_id| {
            if bundle_id == WEB_CARRIER {
                web_app(process.object(), pid)
            } else {
                unbundled(bundle_id, &executable)
            }
        }),
    };
    Ok(app.filter(|app| app.id != crate::MAC_APP_BUNDLE_ID))
}

/// The outermost `.app` around `executable`: a helper often has an `.app` of
/// its own inside the one people open.
fn bundle_of(executable: &Path) -> Option<&Path> {
    executable
        .ancestors()
        .skip(1)
        .filter(|folder| {
            folder
                .extension()
                .is_some_and(|extension| extension.eq_ignore_ascii_case("app"))
        })
        .last()
}

fn unbundled(bundle_id: String, executable: &Path) -> App {
    if bundle_id == FACETIME_CARRIER {
        return App {
            id: "com.apple.FaceTime".to_owned(),
            name: "FaceTime".to_owned(),
        };
    }
    let file = text(executable.file_name());
    App {
        id: usable_id(bundle_id).unwrap_or_else(|| file_id(&file)),
        name: shown_name(&[], &file),
    }
}

fn web_app(object: u32, pid: i32) -> App {
    web_app_of((object, pid), || {
        let carrier = running_name(pid)?;
        let host = responsible_for(pid)
            .filter(|&host| running_name(host).is_some_and(|host| is_carrier_of(&carrier, &host)))
            .and_then(executable)?;
        bundle_of(&host).map(bundled)
    })
}

/// Remembers only what was found: a host's name can be missing for a moment.
fn web_app_of(process: (u32, i32), find: impl FnOnce() -> Option<App>) -> App {
    if let Some(known) = lock(&WEB_APPS).get(&process) {
        return known.clone();
    }
    let Some(app) = find() else {
        return App {
            // No bundle ID has a colon. This ID lasts only as long as the process.
            id: format!("{WEB_CARRIER}:{}", process.1),
            name: "Web Content".to_owned(),
        };
    };
    remember(&WEB_APPS, process, &app);
    app
}

/// macOS puts the host's name in the carrier's name, in every language. The
/// check is needed because an app started from a terminal can count as the
/// terminal's, and its carrier too.
fn is_carrier_of(carrier: &str, host: &str) -> bool {
    !host.is_empty() && carrier.contains(host)
}

/// What macOS calls a running program. `NSWorkspace` would list them at once,
/// but its list stands still in a process without a main run loop.
fn running_name(pid: i32) -> Option<String> {
    autoreleasepool(|_| {
        let running = NSRunningApplication::runningApplicationWithProcessIdentifier(pid)?;
        running.localizedName().map(|name| name.to_string())
    })
}

fn bundled(bundle: &Path) -> App {
    if let Some(known) = lock(&BUNDLES).get(bundle) {
        return known.clone();
    }
    let file = text(bundle.file_stem());
    let Some(id) = autoreleasepool(|_| claimed_id(bundle)).and_then(usable_id) else {
        // Not remembered: the bundle may be in the middle of an update.
        return App {
            id: file_id(&file),
            name: shown_name(&[], &file),
        };
    };
    let app = App {
        id,
        name: shown_name(&claimed_names(bundle), &file),
    };
    remember(&BUNDLES, bundle.to_owned(), &app);
    app
}

/// Read from disk. `NSBundle` keeps its first answer for good, even one from
/// the middle of an update.
#[allow(unsafe_code, reason = "names the types of a property list's entries")]
fn claimed_id(bundle: &Path) -> Option<String> {
    let folder = CFURL::from_directory_path(bundle)?;
    let info = CFBundle::info_dictionary_in_directory(Some(&folder))?;
    // SAFETY: A property list's dictionary has strings as keys, and every
    // value is a Core Foundation object.
    let info = unsafe { info.cast_unchecked::<CFString, CFType>() };
    let id = info.get(&CFString::from_static_str("CFBundleIdentifier"))?;
    id.downcast_ref::<CFString>().map(ToString::to_string)
}

/// Best first, in the person's language.
fn claimed_names(bundle: &Path) -> [Option<String>; 2] {
    autoreleasepool(|_| {
        let bundle = NSBundle::bundleWithPath(&NSString::from_str(&bundle.to_string_lossy()));
        ["CFBundleDisplayName", "CFBundleName"].map(|key| {
            bundle
                .as_deref()?
                .objectForInfoDictionaryKey(&NSString::from_str(key))?
                .downcast::<NSString>()
                .ok()
                .map(|name| name.to_string())
        })
    })
}

fn shown_name(claims: &[Option<String>], file: &str) -> String {
    claims
        .iter()
        .flatten()
        .map(String::as_str)
        .chain([file])
        .map(clean)
        .find(|name| !name.is_empty())
        .unwrap_or_else(|| "Unknown App".to_owned())
}

/// `name` on one line, cut to [`MAX_NAME`] characters. Leaves out characters
/// that show nothing, or that hide or reorder the text around them.
fn clean(name: &str) -> String {
    let mut cleaned = String::new();
    let mut count = 0;
    let mut has_gap = false;
    // Persian words and joined emoji need their joiners.
    let mut joiner = None;
    for character in name.chars() {
        // An empty braille cell, which Unicode doesn't count as a space.
        if character.is_whitespace() || character == '\u{2800}' {
            has_gap = count > 0;
            joiner = None;
            continue;
        }
        if matches!(character, '\u{200c}' | '\u{200d}') {
            joiner = (count > 0 && !has_gap).then_some(character);
            continue;
        }
        if is_unsafe(character) {
            continue;
        }
        let between = if has_gap { Some(' ') } else { joiner };
        if count + usize::from(between.is_some()) >= MAX_NAME {
            break;
        }
        count += 1 + usize::from(between.is_some());
        cleaned.extend(between);
        cleaned.push(character);
        has_gap = false;
        joiner = None;
    }
    cleaned
}

/// A control character, or one that Unicode says to show nothing for. Those
/// that turn the writing direction are among them.
fn is_unsafe(character: char) -> bool {
    character.is_control()
        || matches!(
            character,
            '\u{ad}'
                | '\u{34f}'
                | '\u{61c}'
                | '\u{115f}'..='\u{1160}'
                | '\u{17b4}'..='\u{17b5}'
                | '\u{180b}'..='\u{180f}'
                | '\u{200b}'..='\u{200f}'
                | '\u{202a}'..='\u{202e}'
                | '\u{2060}'..='\u{206f}'
                | '\u{3164}'
                | '\u{fe00}'..='\u{fe0f}'
                | '\u{feff}'
                | '\u{ffa0}'
                | '\u{fff0}'..='\u{fff8}'
                | '\u{1bca0}'..='\u{1bca3}'
                | '\u{1d173}'..='\u{1d17a}'
                | '\u{e0000}'..='\u{e0fff}'
        )
}

/// None rather than a shortened ID, which another app could have too.
fn usable_id(id: String) -> Option<String> {
    (!id.is_empty() && id.len() <= MAX_ID && !id.contains(is_unsafe)).then_some(id)
}

fn file_id(file: &str) -> String {
    if file.contains(is_unsafe) {
        file.escape_debug().to_string()
    } else {
        file.to_owned()
    }
}

fn remember<K: Ord>(known: &Mutex<BTreeMap<K, App>>, key: K, app: &App) {
    let mut known = lock(known);
    if known.len() >= MAX_KNOWN {
        known.pop_first();
    }
    known.insert(key, app.clone());
}

fn lock<K, V>(known: &Mutex<BTreeMap<K, V>>) -> MutexGuard<'_, BTreeMap<K, V>> {
    known.lock().unwrap_or_else(PoisonError::into_inner)
}

fn text(name: Option<&OsStr>) -> String {
    name.map(|name| name.to_string_lossy().into_owned())
        .unwrap_or_default()
}

pub(super) fn forget() {
    lock(&BUNDLES).clear();
    lock(&WEB_APPS).clear();
    lock(&LAST_LOOK).clear();
}

pub(super) struct Listeners {
    waker: Waker,
    active: Option<Active>,
}

struct Active {
    /// What Core Audio hands each listener in place of a pointer.
    number: usize,
    /// By Core Audio ID.
    processes: BTreeMap<u32, Followed>,
    sleep: Option<SleepWatch>,
}

struct Followed {
    /// `None` when it couldn't be read.
    pid: Option<i32>,
    /// The properties that still lack a listener.
    missing: Vec<ca::PropAddr>,
}

/// Whom to wake for each [`Active`], by its number. A static, because Core
/// Audio can still be in a listener after it was removed. Core Audio waits for
/// this lock, so it is never held during a call to it.
static LISTENING: Mutex<BTreeMap<usize, Listening>> = Mutex::new(BTreeMap::new());

struct Listening {
    waker: Waker,
    /// Core Audio's service restarted, and forgot every listener.
    is_forgotten: bool,
}

const ON_THE_SYSTEM: [(ca::PropSelector, ca::PropListenerFn); 2] = [
    (ca::PropSelector::HW_PROCESS_OBJ_LIST, wake),
    (SERVICE_RESTARTED, wake_forgotten),
];

/// `kAudioHardwarePropertyServiceRestarted`, which cidre lacks.
const SERVICE_RESTARTED: ca::PropSelector = ca::PropSelector(u32::from_be_bytes(*b"srst"));

/// On macOS 27, Core Audio reports no change of input or output alone, though
/// its header says it does. The devices a process uses change with them.
const ON_A_PROCESS: [ca::PropAddr; 5] = [
    ca::PropSelector::PROCESS_IS_RUNNING.global_addr(),
    ca::PropSelector::PROCESS_IS_RUNNING_INPUT.global_addr(),
    ca::PropSelector::PROCESS_IS_RUNNING_OUTPUT.global_addr(),
    ca::PropSelector::PROCESS_DEVICES.input_addr(),
    ca::PropSelector::PROCESS_DEVICES.output_addr(),
];

impl Listeners {
    pub(super) fn new(waker: Waker) -> Self {
        Self {
            waker,
            active: None,
        }
    }

    pub(super) fn look(&mut self) -> Result<Snapshot, Error> {
        self.active.take_if(|active| active.is_forgotten());
        let active = match &mut self.active {
            Some(active) => active,
            None => self.active.insert(Active::start(self.waker.clone())?),
        };
        if active.sleep.is_none() {
            static WARNING: Once = Once::new();
            active.sleep = SleepWatch::start(self.waker.clone());
            if active.sleep.is_none() {
                WARNING.call_once(|| tracing::warn!("could not watch for the Mac's sleep"));
            }
        }
        let listed = Process::list()?;
        let followed = active.follow(&listed);
        let mut snapshot = snapshot(listed);
        snapshot.is_complete &= followed && active.sleep.is_some();
        Ok(snapshot)
    }

    pub(super) fn stop(&mut self) {
        self.active = None;
    }
}

impl Active {
    fn start(waker: Waker) -> Result<Self, Error> {
        static NEXT: AtomicUsize = AtomicUsize::new(1);
        let active = Self {
            number: NEXT.fetch_add(1, Ordering::Relaxed),
            processes: BTreeMap::new(),
            sleep: None,
        };
        let listening = Listening {
            waker,
            is_forgotten: false,
        };
        lock(&LISTENING).insert(active.number, listening);
        for (property, listener) in ON_THE_SYSTEM {
            active
                .add(*ca::System::OBJ, &property.global_addr(), listener)
                .map_err(|error| native_error("watch which apps use audio", error))?;
        }
        Ok(active)
    }

    fn is_forgotten(&self) -> bool {
        lock(&LISTENING)
            .get(&self.number)
            .is_none_or(|listening| listening.is_forgotten)
    }

    fn follow(&mut self, listed: &[Process]) -> bool {
        let listed = listed
            .iter()
            .filter_map(|process| match process.pid() {
                Ok(None) => None,
                Ok(pid) => Some((process.object(), pid)),
                Err(_) => Some((process.object(), None)),
            })
            .collect();
        for gone in gone(&self.processes, &listed) {
            self.processes.remove(&gone);
            self.remove_process(gone);
        }
        let mut is_complete = true;
        for (process, pid) in listed {
            let missing = match self.processes.remove(&process) {
                Some(followed) => followed.missing,
                None => ON_A_PROCESS.into(),
            };
            let mut followed = Followed { pid, missing };
            is_complete &= followed.listen(|property| self.add(ca::Obj(process), property, wake));
            self.processes.insert(process, followed);
        }
        is_complete
    }

    fn remove_process(&self, process: u32) {
        for property in &ON_A_PROCESS {
            self.remove(ca::Obj(process), property, wake);
        }
    }

    fn add(
        &self,
        object: ca::Obj,
        property: &ca::PropAddr,
        listener: ca::PropListenerFn,
    ) -> os::Result {
        object.add_prop_listener(property, listener, self.client_data())
    }

    /// Fails for a process that quit, and once the service restarted. The
    /// listener is gone then too.
    fn remove(&self, object: ca::Obj, property: &ca::PropAddr, listener: ca::PropListenerFn) {
        let removed = object.remove_prop_listener(property, listener, self.client_data());
        if let Err(error) = removed {
            tracing::debug!(%error, "an audio listener was already gone");
        }
    }

    fn client_data(&self) -> *mut c_void {
        ptr::without_provenance_mut(self.number)
    }
}

impl Followed {
    fn listen(&mut self, mut add: impl FnMut(&ca::PropAddr) -> os::Result) -> bool {
        static WARNING: Once = Once::new();
        self.missing.retain(|property| match add(property) {
            Ok(()) => false,
            // It quit since it was listed.
            Err(error) if error == ca::hardware_err::BAD_OBJ => false,
            Err(error) => {
                WARNING.call_once(|| {
                    tracing::warn!(%error, "could not watch how a process uses audio");
                });
                true
            }
        });
        self.pid.is_some() && self.missing.is_empty()
    }
}

/// Core Audio gives the ID of a process that quit to another one, which has a
/// new process ID.
fn gone(followed: &BTreeMap<u32, Followed>, listed: &BTreeMap<u32, Option<i32>>) -> Vec<u32> {
    followed
        .iter()
        .filter(|(process, followed)| match listed.get(process) {
            None => true,
            Some(None) => false,
            Some(pid) => *pid != followed.pid,
        })
        .map(|(&process, _)| process)
        .collect()
}

impl Drop for Active {
    fn drop(&mut self) {
        for (property, listener) in ON_THE_SYSTEM {
            self.remove(*ca::System::OBJ, &property.global_addr(), listener);
        }
        for &process in self.processes.keys() {
            self.remove_process(process);
        }
        lock(&LISTENING).remove(&self.number);
    }
}

extern "C-unwind" fn wake(
    _: ca::Obj,
    _: u32,
    _: *const ca::PropAddr,
    number: *mut c_void,
) -> os::Status {
    if let Some(listening) = lock(&LISTENING).get(&number.addr()) {
        listening.waker.wake();
    }
    os::Status::NO_ERR
}

extern "C-unwind" fn wake_forgotten(
    _: ca::Obj,
    _: u32,
    _: *const ca::PropAddr,
    number: *mut c_void,
) -> os::Status {
    if let Some(listening) = lock(&LISTENING).get_mut(&number.addr()) {
        listening.is_forgotten = true;
        listening.waker.wake();
    }
    os::Status::NO_ERR
}

#[cfg(test)]
mod tests {
    use std::process::Command;
    use std::time::{Duration, Instant};

    use aria_primitives::process::ChildProcess;
    use cidre::{cat, cf};

    use super::super::Changes;
    use super::*;
    use crate::process::of_user;

    const BRAVE: &str = "/Applications/Brave Browser.app";
    const BRAVE_HELPER: &str = "/Applications/Brave Browser.app/Contents/Frameworks/\
        Brave Browser Framework.framework/Versions/159.1/Helpers/\
        Brave Browser Helper (Renderer).app/Contents/MacOS/Brave Browser Helper (Renderer)";

    fn app(id: &str) -> App {
        App {
            id: id.to_owned(),
            name: id.to_owned(),
        }
    }

    fn audio(app: App, plays: bool, records: bool) -> AppAudio {
        AppAudio {
            app,
            plays,
            records,
        }
    }

    fn failed<T>() -> Result<T, Error> {
        Err(Error::UnsupportedOs)
    }

    #[test]
    fn a_helper_belongs_to_the_outermost_app() {
        assert_eq!(bundle_of(Path::new(BRAVE_HELPER)), Some(Path::new(BRAVE)));
        assert_eq!(
            bundle_of(Path::new(
                "/Applications/Brave Browser.app/Contents/MacOS/Brave Browser"
            )),
            Some(Path::new(BRAVE))
        );
    }

    #[test]
    fn a_program_outside_any_app_has_no_bundle() {
        assert_eq!(bundle_of(Path::new("/usr/bin/afplay")), None);
        assert_eq!(bundle_of(Path::new("/opt/tools/player.app")), None);
    }

    fn write_info(bundle: &Path, entries: &[(&str, &str)]) {
        let entries: String = entries
            .iter()
            .map(|(key, value)| format!("<key>{key}</key><string>{value}</string>"))
            .collect();
        std::fs::create_dir_all(bundle.join("Contents")).unwrap();
        std::fs::write(
            bundle.join("Contents/Info.plist"),
            format!(r#"<?xml version="1.0"?><plist version="1.0"><dict>{entries}</dict></plist>"#),
        )
        .unwrap();
    }

    #[test]
    fn a_bundle_gives_its_identifier_and_display_name() {
        let folder = tempfile::tempdir().unwrap();
        let bundle = folder.path().join("calls-2.app");
        write_info(
            &bundle,
            &[
                ("CFBundleIdentifier", "test.calls"),
                ("CFBundleName", "calls"),
                ("CFBundleDisplayName", "Good Calls"),
            ],
        );

        let read = bundled(&bundle);
        assert_eq!(
            (read.id.as_str(), read.name.as_str()),
            ("test.calls", "Good Calls")
        );

        std::fs::remove_dir_all(&bundle).unwrap();
        assert_eq!(bundled(&bundle), read, "the bundle was read again");
    }

    #[test]
    fn a_bundle_read_during_an_update_is_read_again() {
        let folder = tempfile::tempdir().unwrap();
        let bundle = folder.path().join("My Game.app");
        std::fs::create_dir_all(&bundle).unwrap();
        assert_eq!(bundled(&bundle), app("My Game"));

        write_info(&bundle, &[("CFBundleIdentifier", "test.game")]);
        assert_eq!(bundled(&bundle).id, "test.game");
    }

    #[test]
    fn a_name_is_one_short_line_of_plain_text() {
        assert_eq!(clean(" Zoom\n\t  Work\u{2028}place "), "Zoom Work place");
        assert_eq!(clean("\u{1b}[31mZo\u{202e}om\u{2069}\0"), "[31mZoom");
        assert_eq!(clean(&"é".repeat(65)), "é".repeat(64));
        assert_eq!(clean(&format!("{} b", "a".repeat(63))), "a".repeat(63));
    }

    #[test]
    fn a_name_keeps_only_what_shows() {
        for hidden in [
            '\u{200b}',
            '\u{2060}',
            '\u{feff}',
            '\u{ad}',
            '\u{3164}',
            '\u{e0041}',
        ] {
            assert_eq!(clean(&format!("Zo{hidden}om{hidden}")), "Zoom");
            let blank = Some(format!("{hidden} \u{200d}{hidden}"));
            assert_eq!(shown_name(&[blank], "zoom.us"), "zoom.us");
        }
        let persian = "\u{646}\u{6cc}\u{645}\u{200c}\u{641}\u{627}\u{635}\u{644}\u{647}";
        assert_eq!(clean(persian), persian);
        assert_eq!(clean("👩\u{200d}💻"), "👩\u{200d}💻");
        assert_eq!(clean("\u{200d}Zoom \u{200d}Calls\u{200d}"), "Zoom Calls");
        assert_eq!(clean("\u{2800}Zoom\u{2800}\u{2800}Calls"), "Zoom Calls");
        let blank = Some("\u{2800}".to_owned());
        assert_eq!(shown_name(&[blank], "zoom.us"), "zoom.us");
    }

    #[test]
    fn a_name_with_nothing_to_show_gives_way_to_the_next_one() {
        let blank = || Some("\u{202e} \u{1b}".to_owned());
        assert_eq!(
            shown_name(&[blank(), Some("Calls".into())], "file"),
            "Calls"
        );
        assert_eq!(shown_name(&[blank(), None], "My\u{202e} Game"), "My Game");
        assert_eq!(shown_name(&[], "\u{202e}"), "Unknown App");
    }

    #[test]
    fn an_unusable_id_gives_way_to_the_file_name() {
        let player = |id: &str| unbundled(id.to_owned(), Path::new("/opt/player")).id;
        assert_eq!(player(&"x".repeat(255)), "x".repeat(255));
        assert_eq!(player(&"x".repeat(256)), "player");
        assert_eq!(player("us.zoom\u{1b}.xos"), "player");

        let hidden = unbundled(String::new(), Path::new("/opt/pla\u{1b}yer"));
        assert_eq!(
            hidden,
            App {
                id: "pla\\u{1b}yer".into(),
                name: "player".into()
            }
        );
    }

    #[test]
    fn a_web_carrier_has_its_hosts_name_in_every_language() {
        for carrier in [
            "Safari Graphics and Media",
            "Safari-Grafiken und -Medien",
            "Gráficos y contenido multimedia de Safari",
            "Safariのグラフィックとメディア",
        ] {
            assert!(is_carrier_of(carrier, "Safari"), "{carrier}");
            assert!(!is_carrier_of(carrier, "Terminal"), "{carrier}");
        }
        assert!(!is_carrier_of("Safari Graphics and Media", ""));
    }

    #[test]
    #[ignore = "needs an app that shows web pages, such as Passwords"]
    fn every_web_carrier_that_runs_has_a_host() {
        let carriers: Vec<_> = of_user(rustix::process::getuid().as_raw())
            .into_iter()
            .filter(|&pid| executable(pid).is_some_and(|path| path.ends_with(WEB_CARRIER)))
            .collect();
        assert!(!carriers.is_empty());
        for pid in carriers {
            assert_ne!(web_app(0, pid).name, "Web Content", "{pid}");
        }
    }

    #[test]
    fn only_a_failed_listener_on_a_live_process_needs_another_try() {
        let process = || Followed {
            pid: Some(10),
            missing: ON_A_PROCESS.into(),
        };
        let mut followed = process();
        let mut failure = Some(Err(ca::hardware_err::UNKNOWN_PROP));
        assert!(!followed.listen(|_| failure.take().unwrap_or(Ok(()))));
        let mut retried = 0;
        assert!(followed.listen(|_| {
            retried += 1;
            Ok(())
        }));
        assert_eq!(retried, 1);
        assert!(followed.listen(|_| panic!("already listening")));
        assert!(process().listen(|_| Err(ca::hardware_err::BAD_OBJ)));
    }

    #[test]
    fn an_id_that_went_to_another_process_is_followed_anew() {
        let followed = [(1, Some(10)), (2, Some(20)), (3, Some(30)), (4, None)]
            .map(|(process, pid)| {
                let missing = Vec::new();
                (process, Followed { pid, missing })
            })
            .into();
        let listed = [(1, Some(10)), (2, Some(21)), (3, None), (5, Some(50))].into();
        assert_eq!(gone(&followed, &listed), [2, 4]);
    }

    #[test]
    fn web_carriers_nobody_claims_are_apps_of_their_own() {
        let gone = [web_app(1, i32::MAX - 1), web_app(2, i32::MAX)];

        assert_ne!(gone[0].id, gone[1].id);
        assert_eq!(gone[0].name, "Web Content");
    }

    #[test]
    fn a_web_carrier_whose_host_was_found_late_keeps_it() {
        let process = (u32::MAX, i32::MAX - 2);
        assert_eq!(web_app_of(process, || None).name, "Web Content");
        let safari = app("com.apple.Safari");
        assert_eq!(web_app_of(process, || Some(safari.clone())), safari);
        assert_eq!(web_app_of(process, || None), safari);
    }

    #[test]
    fn a_process_that_cant_be_read_hides_no_other() {
        let listed = || {
            [
                (3, failed()),
                (4, Ok(Some(app("us.zoom.xos")))),
                (5, Ok(None)),
                (6, failed()),
            ]
        };

        assert_eq!(belonging_to("us.zoom.xos", &[], listed()), [4]);
        assert_eq!(belonging_to("us.zoom.xos", &[5, 6], listed()), [4, 6]);
    }

    #[test]
    fn a_missed_first_read_is_retried_without_another_change() {
        let mut changes = Changes::new();
        let mut last = BTreeMap::new();
        let zoom = || audio(app("us.zoom.xos"), true, true);
        let music = || audio(app("com.apple.Music"), true, false);
        let missed = used_now(&mut last, [(4, failed()), (5, Ok(Some(music())))]);
        assert_eq!(changes.after_look(Ok(missed)).unwrap(), [music()]);
        assert_eq!(changes.until_next_look(None), Some(Duration::from_secs(1)));

        let read = used_now(&mut last, [(4, Ok(Some(zoom()))), (5, Ok(None))]);
        assert_eq!(changes.after_look(Ok(read)).unwrap(), [zoom()]);
        assert_eq!(changes.until_next_look(None), None);

        for seconds in [1, 2] {
            let missed = used_now(&mut last, [(4, failed())]);
            assert_eq!(changes.after_look(Ok(missed)).unwrap(), [zoom()]);
            let retry = Some(Duration::from_secs(seconds));
            assert_eq!(changes.until_next_look(None), retry);
            let sooner = Some(Duration::from_millis(500));
            assert_eq!(changes.until_next_look(sooner), sooner);
        }
    }

    #[test]
    fn a_process_that_cant_be_read_counts_as_it_did_before() {
        let zoom = || audio(app("us.zoom.xos"), true, true);
        let mut last = BTreeMap::new();

        assert!(used_now(&mut last, [(4, failed())]).apps.is_empty());
        assert_eq!(used_now(&mut last, [(4, Ok(Some(zoom())))]).apps, [zoom()]);
        assert_eq!(used_now(&mut last, [(4, failed())]).apps, [zoom()]);
        assert_eq!(used_now(&mut last, [(4, failed())]).apps, [zoom()]);

        assert!(used_now(&mut last, [(4, Ok(None))]).apps.is_empty());
        assert!(used_now(&mut last, [(4, failed())]).apps.is_empty());
    }

    #[test]
    fn a_process_gone_from_the_list_is_forgotten() {
        let zoom = audio(app("us.zoom.xos"), true, true);
        let mut last = BTreeMap::new();
        used_now(&mut last, [(4, Ok(Some(zoom)))]);

        assert!(used_now(&mut last, [(5, Ok(None))]).apps.is_empty());
        assert!(last.is_empty());
        assert!(used_now(&mut last, [(4, failed())]).apps.is_empty());
    }

    #[test]
    fn what_is_remembered_stays_bounded() {
        let known = Mutex::new(BTreeMap::new());
        for key in 0..=MAX_KNOWN {
            remember(&known, key, &app("a"));
        }

        let known = lock(&known);
        assert_eq!(known.len(), MAX_KNOWN);
        assert!(known.contains_key(&MAX_KNOWN));
    }

    #[test]
    fn processes_of_one_app_count_together() {
        let used = by_app(vec![
            audio(app("us.zoom.xos"), true, false),
            audio(app("com.brave.Browser"), false, true),
            audio(app("us.zoom.xos"), true, false),
            audio(app("com.brave.Browser"), true, false),
        ]);

        assert_eq!(
            used,
            [
                audio(app("com.brave.Browser"), true, true),
                audio(app("us.zoom.xos"), true, false),
            ]
        );
    }

    #[test]
    fn facetime_and_the_program_that_carries_its_calls_are_one_app() {
        let facetime = bundled(Path::new("/System/Applications/FaceTime.app"));
        let carrier = unbundled(
            "com.apple.avconferenced".to_owned(),
            Path::new("/usr/libexec/avconferenced"),
        );

        let used = by_app(vec![
            audio(facetime.clone(), true, false),
            audio(carrier, false, true),
        ]);

        assert_eq!(used, [audio(facetime, true, true)]);
    }

    #[test]
    fn a_one_app_tap_takes_in_helpers_as_they_come_and_go() {
        let brave = || app("com.brave.Browser");
        let music = || app("com.apple.Music");
        let hears = |listed: Vec<(u32, App)>| {
            let listed = listed
                .into_iter()
                .map(|(object, app)| (object, Ok(Some(app))));
            belonging_to("com.brave.Browser", &[], listed)
        };

        assert_eq!(hears(vec![(9, music()), (4, brave())]), [4]);
        assert_eq!(
            hears(vec![(12, brave()), (9, music()), (4, brave())]),
            [4, 12]
        );
        assert_eq!(hears(vec![(12, brave()), (9, music())]), [12]);
        assert!(hears(vec![(9, music())]).is_empty());
    }

    fn play_silence(folder: &Path, seconds: u32) -> ChildProcess {
        const RATE: u32 = 48_000;
        let bytes = RATE * 2 * seconds;
        let mut wav = Vec::new();
        wav.extend(b"RIFF");
        wav.extend((36 + bytes).to_le_bytes());
        wav.extend(b"WAVEfmt ");
        wav.extend(16_u32.to_le_bytes());
        wav.extend([1_u16, 1].map(u16::to_le_bytes).concat());
        wav.extend([RATE, RATE * 2].map(u32::to_le_bytes).concat());
        wav.extend([2_u16, 16].map(u16::to_le_bytes).concat());
        wav.extend(b"data");
        wav.extend(bytes.to_le_bytes());
        wav.resize(wav.len() + bytes as usize, 0);
        let file = folder.join("silence.wav");
        std::fs::write(&file, wav).unwrap();
        ChildProcess::spawn(Command::new(PLAYER).arg(file)).unwrap()
    }

    const PLAYER: &str = "/usr/bin/afplay";

    fn player_plays() -> bool {
        Process::list().unwrap().into_iter().any(|process| {
            // One that is quitting can answer with an error.
            let path = process.pid().ok().flatten().and_then(executable);
            path.as_deref() == Some(Path::new(PLAYER)) && matches!(process.plays(), Ok(Some(true)))
        })
    }

    fn wait_until(changes: &mut Changes, is_met: impl Fn() -> bool) {
        let limit = Duration::from_secs(20);
        let began = Instant::now();
        while !is_met() {
            changes.wait(Some(limit));
            assert!(began.elapsed() < limit, "Core Audio reported no change");
            changes.look().unwrap();
        }
    }

    #[test]
    #[ignore = "only runs for the test below"]
    fn play_and_record_as_told() {
        if std::env::var_os(AS_TOLD).is_none() {
            return;
        }
        let output = ca::System::default_output_device().unwrap();
        let input = ca::System::default_input_device().unwrap();
        let uids = [output.uid().unwrap(), input.uid().unwrap()];
        let duplex = duplex(&uids);
        let io = |device: &ca::Device| device.create_io_proc_id(stay_silent, None).unwrap();
        let (plays, records, does_both) = (io(&output), io(&input), io(&duplex));
        let (mut output, mut input) = (Some(output), Some(input));
        let (mut playing, mut recording) = (None, None);
        let mut duplex = Some(duplex);
        let mut doing_both = None;
        for order in std::io::stdin().lines() {
            match order.unwrap().as_str() {
                "play" => playing = output.take().map(|it| start(Held(it), plays)),
                "play no more" => output = playing.take().map(|it| it.stop().unwrap().0),
                "record" => recording = input.take().map(|it| start(Held(it), records)),
                "record no more" => input = recording.take().map(|it| it.stop().unwrap().0),
                "do both" => doing_both = duplex.take().map(|it| start(it, does_both)),
                "do neither" => duplex = doing_both.take().map(|it| it.stop().unwrap()),
                other => panic!("{other}"),
            }
        }
    }

    const AS_TOLD: &str = "ARIA_TEST_AUDIO_AS_TOLD";

    struct Held(ca::Device);

    impl AsRef<ca::Device> for Held {
        fn as_ref(&self) -> &ca::Device {
            &self.0
        }
    }

    fn start<D: AsRef<ca::Device>>(
        device: D,
        io: ca::DeviceIoProcId,
    ) -> ca::hardware::StartedDevice<D> {
        ca::device_start(device, Some(io)).unwrap()
    }

    fn duplex(uids: &[cidre::arc::R<cf::String>; 2]) -> ca::AggregateDevice {
        use ca::aggregate_device_keys as keys;
        let parts = uids.each_ref().map(|uid| {
            cf::DictionaryOf::with_keys_values(&[ca::sub_device_keys::uid()], &[uid.as_type_ref()])
        });
        let parts = parts.each_ref().map(AsRef::as_ref);
        ca::AggregateDevice::with_desc(&cf::DictionaryOf::with_keys_values(
            &[keys::is_private(), keys::uid(), keys::sub_device_list()],
            &[
                cf::Boolean::value_true().as_type_ref(),
                &cf::Uuid::new().to_cf_string(),
                &cf::ArrayOf::from_slice(&parts),
            ],
        ))
        .unwrap()
    }

    /// Core Audio hands over zeroed output, and the input is dropped unread.
    extern "C" fn stay_silent(
        _: ca::Device,
        _: &cat::AudioTimeStamp,
        _: &cat::AudioBufList<1>,
        _: &cat::AudioTimeStamp,
        _: &mut cat::AudioBufList<1>,
        _: &cat::AudioTimeStamp,
        _: Option<&mut c_void>,
    ) -> os::Status {
        os::Status::NO_ERR
    }

    #[test]
    #[ignore = "plays silence, turns the microphone on, and drops what it hears"]
    fn a_wait_ends_with_each_thing_another_process_starts_or_stops() {
        let test = std::env::current_exe().unwrap();
        let mut command = Command::new(&test);
        command
            .args(["--ignored", "--exact"])
            .arg("app_audio::macos::tests::play_and_record_as_told")
            .env(AS_TOLD, "")
            .stdin(std::process::Stdio::piped());
        let mut child = ChildProcess::spawn(&mut command).unwrap();
        let mut orders = child.take_stdin().unwrap();
        let this = std::process::id().cast_signed();
        let does = || {
            let is_child = |process: &Process| {
                let pid = process.pid().ok().flatten().filter(|&pid| pid != this);
                pid.and_then(executable).as_ref() == Some(&test)
            };
            let child = Process::list().unwrap().into_iter().find(is_child);
            child.map_or((false, false), |child| {
                let is_on = |answer: Result<Option<bool>, Error>| answer.unwrap() == Some(true);
                (is_on(child.plays()), is_on(child.records()))
            })
        };
        let mut changes = Changes::new();
        changes.look().unwrap();

        for (order, expected) in [
            ("play", (true, false)),
            ("record", (true, true)),
            ("record no more", (true, false)),
            ("record", (true, true)),
            ("play no more", (false, true)),
            ("play", (true, true)),
            ("play no more", (false, true)),
            ("record no more", (false, false)),
            ("do both", (true, true)),
            ("do neither", (false, false)),
        ] {
            use std::io::Write;
            writeln!(orders, "{order}").unwrap();
            eprintln!("{order}");
            wait_until(&mut changes, || does() == expected);
        }
    }

    #[test]
    #[ignore = "plays silence, and needs an output device"]
    fn a_wait_ends_as_another_process_starts_and_stops_playing() {
        let folder = tempfile::tempdir().unwrap();
        let mut changes = Changes::new();
        changes.look().unwrap();
        let number = |changes: &Changes| changes.listeners.active.as_ref().unwrap().number;

        for _ in 0..2 {
            let _player = play_silence(folder.path(), 2);
            wait_until(&mut changes, player_plays);
            wait_until(&mut changes, || !player_plays());

            // As if Core Audio's service restarted, which takes a password.
            let before = number(&changes);
            wake_forgotten(
                *ca::System::OBJ,
                0,
                ptr::null(),
                ptr::without_provenance_mut(before),
            );
            changes.wait(None);
            changes.look().unwrap();
            assert_ne!(number(&changes), before, "the old listeners are gone");
        }
    }

    #[test]
    fn a_listener_called_after_it_was_removed_wakes_nobody() {
        let mut changes = Changes::new();
        changes.look().unwrap();
        let number = changes.listeners.active.as_ref().unwrap().number;
        changes.stop_listening();
        // Takes a wake that Core Audio sent before that.
        changes.wait(Some(Duration::ZERO));

        wake(
            *ca::System::OBJ,
            0,
            ptr::null(),
            ptr::without_provenance_mut(number),
        );

        let brief = Duration::from_millis(20);
        let asleep = Instant::now();
        changes.wait(Some(brief));
        assert!(asleep.elapsed() >= brief);
    }
}
