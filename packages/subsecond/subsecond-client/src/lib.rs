//! Loads the patches of `dx serve` into a program that doesn't use Dioxus.
//!
//! `dioxus-devtools` does the same for an app made with Dioxus, and needs much of Dioxus for it.

pub use subsecond;

use serde::Deserialize;
use std::{
    net::TcpStream,
    time::{Duration, Instant},
};
use subsecond_types::JumpTable;
use tungstenite::{Message, WebSocket, stream::MaybeTlsStream};

/// What happened to the connection or a patch, for the program's log.
#[derive(Debug)]
pub enum Event {
    Connected,
    /// The program runs a patch from its next call through the jump table on.
    Patched {
        functions: usize,
        load: Duration,
    },
    PatchFailed(String),
    /// The connection ended, or could not be made. It is tried again.
    Disconnected(String),
}

/// Listens to the dev server at `server` (`<host>:<port>`) for as long as the program runs, and loads each patch it sends.
///
/// Call [`subsecond::set_aslr_reference`] first if the code to patch is in a library.
pub fn listen(server: String, mut on_event: impl FnMut(Event) + Send + 'static) {
    std::thread::spawn(move || {
        // The server knows the build a program was started from by its `build_id`, which is 0 for the only one here.
        let endpoint = format!(
            "ws://{server}/_dioxus?aslr_reference={}&build_id=0&pid={}",
            subsecond::aslr_reference(),
            std::process::id()
        );
        // Tells of the first failure in a row, not of each try.
        let mut told = false;
        loop {
            match tungstenite::connect(&endpoint) {
                Ok((socket, _)) => {
                    told = false;
                    on_event(Event::Connected);
                    let why = receive(socket, &mut on_event);
                    on_event(Event::Disconnected(why));
                }
                Err(err) if !told => {
                    told = true;
                    on_event(Event::Disconnected(err.to_string()));
                }
                Err(_) => {}
            }
            // A headset's Wi-Fi sleeps. The server sends the newest patch again to who comes back.
            std::thread::sleep(Duration::from_secs(1));
        }
    });
}

/// Loads patches until the connection ends, and says why it did.
fn receive(
    mut socket: WebSocket<MaybeTlsStream<TcpStream>>,
    on_event: &mut impl FnMut(Event),
) -> String {
    loop {
        let message = match socket.read() {
            Ok(message) => message,
            Err(err) => return err.to_string(),
        };
        let started = Instant::now();
        let patched = match message {
            Message::Text(text) => jump_table(text.as_bytes()).map(load),
            #[cfg(target_os = "android")]
            Message::Binary(packed) => match unpack(&packed) {
                // Its file is open until the library is loaded.
                Ok((table, _library)) => table.map(load),
                Err(err) => Some(Err(format!("Not a patch: {err}"))),
            },
            _ => None,
        };
        match patched {
            Some(Ok(functions)) => on_event(Event::Patched {
                functions,
                load: started.elapsed(),
            }),
            Some(Err(why)) => on_event(Event::PatchFailed(why)),
            None => {}
        }
    }
}

fn load(table: JumpTable) -> Result<usize, String> {
    let functions = table.map.len();
    // SAFETY: the server made the table for this process, whose number `jump_table` checked.
    unsafe { subsecond::apply_patch(table) }.map_err(|err| err.to_string())?;
    Ok(functions)
}

/// The part of `dioxus_devtools_types::DevserverMsg` that a patch is in.
#[derive(Deserialize)]
struct Reload {
    #[serde(rename = "HotReload")]
    hot_reload: Patch,
}

#[derive(Deserialize)]
struct Patch {
    jump_table: Option<JumpTable>,
    for_pid: Option<u32>,
}

/// The patch in a message, if it has one and that is for this process.
fn jump_table(json: &[u8]) -> Option<JumpTable> {
    let reload: Reload = serde_json::from_slice(json).ok()?;
    let patch = reload.hot_reload;
    (patch.for_pid == Some(std::process::id()))
        .then_some(patch.jump_table)
        .flatten()
}

/// A patch that came with its library, which is put in a file of this process's own.
#[cfg(target_os = "android")]
fn unpack(packed: &[u8]) -> Result<(Option<JumpTable>, std::fs::File), Box<dyn std::error::Error>> {
    use std::{io::Write, os::fd::FromRawFd};

    let bytes = lz4_flex::decompress_size_prepended(packed)?;
    let (length, rest) = bytes.split_first_chunk::<4>().ok_or("too short")?;
    let (json, library) = rest
        .split_at_checked(u32::from_le_bytes(*length) as usize)
        .ok_or("too short")?;
    let mut table = jump_table(json);
    // SAFETY: the name is a C string.
    let fd = unsafe { libc::memfd_create(c"patch".as_ptr(), libc::MFD_CLOEXEC) };
    if fd < 0 {
        return Err(std::io::Error::last_os_error().into());
    }
    // SAFETY: just made, and nobody else's.
    let mut file = unsafe { std::fs::File::from_raw_fd(fd) };
    file.write_all(library)?;
    if let Some(table) = &mut table {
        table.lib = format!("/proc/self/fd/{fd}").into();
    }
    Ok((table, file))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn message(pid: u32) -> String {
        // As `dx` writes it, with fields that only Dioxus apps use.
        format!(
            r#"{{"HotReload":{{"templates":[],"assets":[],"ms_elapsed":300,"jump_table":{{"lib":"/a/b.so","map":{{"16":32}},"aslr_reference":1,"new_base_address":2,"ifunc_count":0}},"for_build_id":0,"for_pid":{pid}}}}}"#
        )
    }

    #[test]
    fn takes_only_the_patches_for_this_process() {
        let table = jump_table(message(std::process::id()).as_bytes()).unwrap();
        assert_eq!(table.map.get(&16), Some(&32));
        assert!(jump_table(message(0).as_bytes()).is_none());
    }

    #[test]
    fn passes_over_what_is_no_patch() {
        assert!(jump_table(br#""HotPatchStart""#).is_none());
        assert!(jump_table(br#"{"HotReload":{"templates":[],"assets":["a.css"],"ms_elapsed":0,"jump_table":null,"for_build_id":null,"for_pid":null}}"#).is_none());
    }
}
