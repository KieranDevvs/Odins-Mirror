//! What hosting needs from Android, which is only reachable from Java
//! (java/.../Phone.java, with the same numbers): capturing the screen and
//! sound, and touching and typing for viewers. Elsewhere this does nothing.

use tokio::sync::watch;

/// Something to do.
#[derive(Debug, Clone, Copy)]
pub enum Do<'a> {
    /// Ask for the permissions sharing needs, then share.
    Start,
    Stop,
    /// How many are watching: the screen is only captured for someone.
    Watchers(usize),
    Video { kbps: u32, fps: u32, hevc: bool },
    Keyframe,
    /// Open a web page.
    Browse(&'a str),
    /// Whether Android lets this app install an update ("yes"). `ask`: open the
    /// setting for it if not.
    MayInstall { ask: bool },
    /// Whether someone's being asked to let the app notify them ("yes"). `ask`:
    /// do so, if they haven't said.
    Notify { ask: bool },
    /// Update to the APK at this path. Empty if Android didn't take it;
    /// `updates::installed` hears how it went.
    Install(&'a str),
    /// Every game controller: its number, a tab, and "1" if its triggers are
    /// analogue, a line each.
    Controllers,
    /// Shake one until told otherwise: its strong motor and its weak one.
    Shake { id: i32, strong: u8, weak: u8 },
    /// A finger was held: say so to it.
    Buzz,
    /// `apps`: separated by commas, the `only` ones to hear or the ones not to.
    Sound { on: bool, only: bool, apps: &'a str },
    /// Places on the screen are 0..1.
    Touch(Finger, f32, f32),
    /// Move what's at (x, y) by (dx, dy), as a finger would.
    Scroll { x: f32, y: f32, dx: f32, dy: f32 },
    /// Android's key code and modifiers.
    Key { code: i32, meta: i32, down: bool },
    Text(&'a str),
    Press(Button),
    /// Say that someone wants to connect (empty: nobody does any more).
    Asking(&'a str),
    /// Put text on the clipboard. `ours`: a person here copied it; otherwise it
    /// came from the other side, and isn't offered back.
    Copy { text: &'a str, ours: bool },
    /// Put a picture on the clipboard: the PNG at this path, in `Cache`.
    CopyImage(&'a str),
    /// What a person has copied since the last time, if the app may see it
    /// (only while it's in front): "text", or "image" and where the PNG is, on
    /// the lines after. `skip`: it isn't wanted, only what comes after it.
    Copied { skip: bool },
    /// Have them choose files; `clip::picked` hears which.
    Pick,
    /// The folder for passing things about; empty when the app starts.
    Cache,
    /// Whether files can be saved to Downloads (Android 10 or later).
    CanSave,
    /// Make a file in Downloads ("pics/a.jpg"): answers with an open file's
    /// number and, on the next line, a name for the two after this.
    Create(&'a str),
    Keep(&'a str),
    Discard(&'a str),
    ShowDownloads,
    /// Say that there are files to save (empty: not any more).
    Files(&'a str),
    /// Answered with every app: its package, a tab and its name, a line each.
    Apps,
    /// Open Android's accessibility settings.
    ControlSettings,
    /// Open Android's settings for this app.
    AppSettings,
}

#[derive(Debug, Clone, Copy, PartialEq)]
pub enum Finger {
    Up,
    Down,
    Move,
}

/// Android's numbers for what a service may press.
#[derive(Debug, Clone, Copy, PartialEq)]
pub enum Button {
    Back = 1,
    Home = 2,
    Recents = 3,
    Notifications = 4,
    /// Lock the screen (Android 9 and later).
    Lock = 8,
}

/// Something that happened, on one of Android's threads.
#[cfg_attr(not(target_os = "android"), allow(dead_code))]
pub enum News<'a> {
    On,
    Off,
    Failed(String),
    /// Someone touched the phone itself.
    Touched,
    /// A video stream begins; `head` goes before every keyframe.
    Stream { width: u32, height: u32, hevc: bool, bt709: bool, full: bool, head: Vec<u8> },
    /// A picture, captured `age_us` ago.
    Frame { data: &'a [u8], keyframe: bool, age_us: u64 },
    /// 10 ms, 48 kHz stereo.
    Sound(&'a [i16]),
}

type Listener = Box<dyn Fn(News) + Send + Sync>;

static LISTENER: std::sync::OnceLock<Listener> = std::sync::OnceLock::new();
static CONTROL: std::sync::LazyLock<watch::Sender<bool>> = std::sync::LazyLock::new(|| watch::channel(false).0);

/// Hear what happens from now on. Once.
pub fn listen(f: Listener) {
    let _ = LISTENER.set(f);
}

#[cfg_attr(not(target_os = "android"), allow(dead_code))]
fn tell(n: News) {
    if let Some(f) = LISTENER.get() {
        f(n);
    }
}

/// Whether viewers can touch and type here: its user has turned that on in
/// Android's accessibility settings.
pub fn control() -> watch::Receiver<bool> {
    CONTROL.subscribe()
}

impl Do<'_> {
    /// The number, four numbers and text Phone.java's `call` takes.
    #[cfg_attr(not(target_os = "android"), allow(dead_code))]
    fn parts(&self) -> (i32, [f32; 4], &str) {
        let yes = |b: bool| if b { 1.0 } else { 0.0 };
        match *self {
            Do::Start => (1, [0.0; 4], ""),
            Do::Stop => (2, [0.0; 4], ""),
            Do::Watchers(n) => (3, [n as f32, 0.0, 0.0, 0.0], ""),
            Do::Video { kbps, fps, hevc } => (4, [kbps as f32, fps as f32, yes(hevc), 0.0], ""),
            Do::Keyframe => (5, [0.0; 4], ""),
            Do::Sound { on, only, apps } => (6, [yes(on), yes(only), 0.0, 0.0], apps),
            Do::Touch(f, x, y) => (7, [f as i32 as f32, x, y, 0.0], ""),
            Do::Scroll { x, y, dx, dy } => (8, [x, y, dx, dy], ""),
            Do::Key { code, meta, down } => (9, [code as f32, meta as f32, yes(down), 0.0], ""),
            Do::Text(s) => (10, [0.0; 4], s),
            Do::Press(b) => (11, [b as i32 as f32, 0.0, 0.0, 0.0], ""),
            Do::Asking(who) => (12, [0.0; 4], who),
            Do::Copy { text, ours } => (13, [yes(ours), 0.0, 0.0, 0.0], text),
            Do::CopyImage(s) => (16, [0.0; 4], s),
            Do::Copied { skip } => (17, [yes(skip), 0.0, 0.0, 0.0], ""),
            Do::Pick => (18, [0.0; 4], ""),
            Do::Cache => (19, [0.0; 4], ""),
            Do::CanSave => (20, [0.0; 4], ""),
            Do::Create(s) => (21, [0.0; 4], s),
            Do::Keep(s) => (22, [1.0, 0.0, 0.0, 0.0], s),
            Do::Discard(s) => (22, [0.0; 4], s),
            Do::ShowDownloads => (23, [0.0; 4], ""),
            Do::Files(s) => (24, [0.0; 4], s),
            Do::Browse(s) => (25, [0.0; 4], s),
            Do::MayInstall { ask } => (26, [yes(ask), 0.0, 0.0, 0.0], ""),
            Do::Install(s) => (27, [0.0; 4], s),
            Do::Notify { ask } => (28, [yes(ask), 0.0, 0.0, 0.0], ""),
            Do::Controllers => (29, [0.0; 4], ""),
            Do::Shake { id, strong, weak } => (30, [id as f32, strong as f32, weak as f32, 0.0], ""),
            Do::Buzz => (31, [0.0; 4], ""),
            Do::Apps => (14, [0.0; 4], ""),
            Do::ControlSettings => (15, [0.0; 4], ""),
            Do::AppSettings => (15, [1.0, 0.0, 0.0, 0.0], ""),
        }
    }
}

/// Do it. The answer is empty for most (and if it didn't work).
#[cfg(target_os = "android")]
pub fn call(what: Do) -> String {
    android::call(what).unwrap_or_else(|e| {
        tracing::warn!("{what:?}: {e}");
        String::new()
    })
}

#[cfg(not(target_os = "android"))]
pub fn call(what: Do) -> String {
    match what {
        // As far as the app can tell, that worked.
        Do::Start => tell(News::On),
        Do::Stop => tell(News::Off),
        Do::Apps => return "com.example.music\tMusic\ncom.example.chat\tChat\n".into(),
        _ => {}
    }
    String::new()
}

/// Called by Phone.java.
#[cfg(target_os = "android")]
mod android {
    use std::sync::OnceLock;

    use jni::errors::{LogErrorAndDefault, Result};
    use jni::objects::{JByteArray, JByteBuffer, JClass, JShortArray, JString};
    use jni::refs::Global;
    use jni::sys::{jboolean, jint, jlong};
    use jni::{jni_sig, jni_str, EnvUnowned, JavaVM};

    use super::{tell, Do, News, CONTROL};

    static PHONE: OnceLock<(JavaVM, Global<JClass<'static>>)> = OnceLock::new();

    pub fn call(what: Do) -> Result<String> {
        let Some((vm, class)) = PHONE.get() else { return Ok(String::new()) };
        let (n, [a, b, c, d], s) = what.parts();
        vm.attach_current_thread(|env| {
            let s = env.new_string(s)?;
            let args = [n.into(), a.into(), b.into(), c.into(), d.into(), (&s).into()];
            let r = env.call_static_method(class, jni_str!("call"), jni_sig!("(IFFFFLjava/lang/String;)Ljava/lang/String;"), &args)?.l()?;
            env.cast_local::<JString>(r)?.try_to_string(env)
        })
    }

    #[unsafe(no_mangle)]
    extern "system" fn Java_io_github_kierandevvs_odinsmirror_Phone_init<'a>(mut env: EnvUnowned<'a>, class: JClass<'a>, _me: JClass<'a>) {
        env.with_env(|env| -> Result<()> {
            let (vm, class) = (env.get_java_vm()?, env.new_global_ref(class)?);
            let _ = PHONE.set((vm, class));
            Ok(())
        })
        .resolve::<LogErrorAndDefault>()
    }

    #[unsafe(no_mangle)]
    extern "system" fn Java_io_github_kierandevvs_odinsmirror_Phone_state<'a>(mut env: EnvUnowned<'a>, _: JClass<'a>, state: jint, why: JString<'a>) {
        env.with_env(|env| -> Result<()> {
            tell(match state {
                0 => News::Off,
                1 => News::On,
                _ => News::Failed(why.try_to_string(env)?),
            });
            Ok(())
        })
        .resolve::<LogErrorAndDefault>()
    }

    #[unsafe(no_mangle)]
    extern "system" fn Java_io_github_kierandevvs_odinsmirror_Phone_picked<'a>(mut env: EnvUnowned<'a>, _: JClass<'a>, stage: jint, what: JString<'a>) {
        env.with_env(|env| -> Result<()> {
            crate::clip::picked(stage, &what.try_to_string(env)?);
            Ok(())
        })
        .resolve::<LogErrorAndDefault>()
    }

    #[unsafe(no_mangle)]
    extern "system" fn Java_io_github_kierandevvs_odinsmirror_Phone_installed<'a>(mut env: EnvUnowned<'a>, _: JClass<'a>, status: jint, why: JString<'a>) {
        env.with_env(|env| -> Result<()> {
            crate::updates::installed(status, why.try_to_string(env)?);
            Ok(())
        })
        .resolve::<LogErrorAndDefault>()
    }

    #[unsafe(no_mangle)]
    extern "system" fn Java_io_github_kierandevvs_odinsmirror_Phone_control<'a>(_: EnvUnowned<'a>, _: JClass<'a>, on: jboolean) {
        CONTROL.send_replace(on);
    }

    #[unsafe(no_mangle)]
    extern "system" fn Java_io_github_kierandevvs_odinsmirror_Phone_controllers<'a>(_: EnvUnowned<'a>, _: JClass<'a>, here: jboolean) {
        if here {
            crate::pads::look();
        } else {
            crate::pads::let_go();
        }
    }

    #[unsafe(no_mangle)]
    extern "system" fn Java_io_github_kierandevvs_odinsmirror_Phone_touched<'a>(_: EnvUnowned<'a>, _: JClass<'a>) {
        tell(News::Touched);
    }

    #[unsafe(no_mangle)]
    extern "system" fn Java_io_github_kierandevvs_odinsmirror_Phone_format<'a>(
        mut env: EnvUnowned<'a>,
        _: JClass<'a>,
        width: jint,
        height: jint,
        hevc: jboolean,
        bt709: jboolean,
        full: jboolean,
        head: JByteArray<'a>,
    ) {
        env.with_env(|env| -> Result<()> {
            let head = env.convert_byte_array(&head)?;
            tell(News::Stream { width: width as u32, height: height as u32, hevc, bt709, full, head });
            Ok(())
        })
        .resolve::<LogErrorAndDefault>()
    }

    #[unsafe(no_mangle)]
    extern "system" fn Java_io_github_kierandevvs_odinsmirror_Phone_frame<'a>(
        mut env: EnvUnowned<'a>,
        _: JClass<'a>,
        data: JByteBuffer<'a>,
        offset: jint,
        size: jint,
        keyframe: jboolean,
        age_us: jlong,
    ) {
        env.with_env(|env| -> Result<()> {
            let start = env.get_direct_buffer_address(&data)?;
            let room = env.get_direct_buffer_capacity(&data)?;
            let (offset, size) = (offset as usize, size as usize);
            if offset.checked_add(size).is_some_and(|end| end <= room) {
                // SAFETY: within the buffer (just checked), which Java holds
                // on to and leaves alone until this returns.
                let data = unsafe { std::slice::from_raw_parts(start.add(offset), size) };
                tell(News::Frame { data, keyframe, age_us: age_us as u64 });
            }
            Ok(())
        })
        .resolve::<LogErrorAndDefault>()
    }

    #[unsafe(no_mangle)]
    extern "system" fn Java_io_github_kierandevvs_odinsmirror_Phone_sound<'a>(mut env: EnvUnowned<'a>, _: JClass<'a>, samples: JShortArray<'a>) {
        env.with_env(|env| -> Result<()> {
            let mut block = [0i16; om_audio::codec::FRAME_LEN];
            samples.get_region(env, 0, &mut block)?;
            tell(News::Sound(&block));
            Ok(())
        })
        .resolve::<LogErrorAndDefault>()
    }
}
