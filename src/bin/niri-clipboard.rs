//! Isolated clipboard helper. The single-threaded process forks a foreground
//! data source; it must not fork inside the async MCP host.
use anyhow::{bail, Context, Result};
use base64::{engine::general_purpose::STANDARD, Engine};
use serde::{Deserialize, Serialize};
use std::io::{self, Read};
use wl_clipboard_rs::{copy, paste};

const LIMIT: usize = 16 * 1024 * 1024;

#[derive(Serialize, Deserialize)]
struct Offer {
    mime: String,
    data: String,
}

fn main() -> Result<()> {
    computer_use_linux::diagnostics::init_session_bus_env_at_startup();
    match std::env::args().nth(1).as_deref() {
        Some("snapshot") => {
            let types = match paste::get_mime_types(
                paste::ClipboardType::Regular,
                paste::Seat::Unspecified,
            ) {
                Ok(types) => types,
                Err(paste::Error::ClipboardEmpty) => {
                    println!("[]");
                    return Ok(());
                }
                Err(error) => return Err(error.into()),
            };
            if types.len() > 64 {
                bail!("clipboard has more than 64 formats");
            }
            let mut types: Vec<_> = types.into_iter().collect();
            types.sort();
            let mut offers = Vec::new();
            let mut total = 0;
            for mime in types {
                let (pipe, _) = paste::get_contents(
                    paste::ClipboardType::Regular,
                    paste::Seat::Unspecified,
                    paste::MimeType::Specific(&mime),
                )?;
                let mut data = Vec::new();
                pipe.take((LIMIT - total + 1) as u64)
                    .read_to_end(&mut data)?;
                total += data.len();
                if total > LIMIT {
                    bail!("clipboard exceeds 16 MiB; refusing to overwrite it");
                }
                offers.push(Offer {
                    mime,
                    data: STANDARD.encode(data),
                });
            }
            println!("{}", serde_json::to_string(&offers)?);
        }
        Some("offer") => {
            let mut input = Vec::new();
            io::stdin()
                .take((LIMIT * 2 + 1) as u64)
                .read_to_end(&mut input)?;
            if input.len() > LIMIT * 2 {
                bail!("clipboard request too large");
            }
            let offers: Vec<Offer> = serde_json::from_slice(&input)?;
            if offers.is_empty() {
                copy::clear(copy::ClipboardType::Regular, copy::Seat::All)?;
            } else {
                let sources = offers
                    .into_iter()
                    .map(|offer| {
                        Ok(copy::MimeSource {
                            source: copy::Source::Bytes(
                                STANDARD
                                    .decode(offer.data)
                                    .context("invalid clipboard base64")?
                                    .into(),
                            ),
                            mime_type: copy::MimeType::Specific(offer.mime),
                        })
                    })
                    .collect::<Result<Vec<_>>>()?;
                let mut options = copy::Options::new();
                options
                    .foreground(true)
                    .omit_additional_text_mime_types(true);
                // Open a readiness pipe before forking so the parent exits with
                // accurate status only after the daemonized child claims the
                // Wayland selection (or reports its error).
                let mut pipe_fds = [0 as libc::c_int; 2];
                // SAFETY: pipe_fds points to a writable 2-int array.
                if unsafe { libc::pipe2(pipe_fds.as_mut_ptr(), libc::O_CLOEXEC) } != 0 {
                    return Err(io::Error::last_os_error()).context("failed to create readiness pipe");
                }
                let read_fd = pipe_fds[0];
                let write_fd = pipe_fds[1];
                // This executable is single-threaded. Fork only here, never
                // inside the async MCP server.
                let pid = unsafe { libc::fork() };
                if pid < 0 {
                    let err = io::Error::last_os_error();
                    unsafe {
                        libc::close(read_fd);
                        libc::close(write_fd);
                    }
                    return Err(err.into());
                }
                if pid > 0 {
                    unsafe {
                        libc::close(write_fd);
                    }
                    let mut status_buf = Vec::new();
                    let mut chunk = [0u8; 512];
                    loop {
                        // SAFETY: chunk is a valid writable buffer.
                        let n = unsafe {
                            libc::read(
                                read_fd,
                                chunk.as_mut_ptr().cast::<libc::c_void>(),
                                chunk.len(),
                            )
                        };
                        if n < 0 {
                            let err = io::Error::last_os_error();
                            if err.kind() == io::ErrorKind::Interrupted {
                                continue;
                            }
                            break;
                        }
                        if n == 0 {
                            break;
                        }
                        let take = (n as usize).min(4096usize.saturating_sub(status_buf.len()));
                        status_buf.extend_from_slice(&chunk[..take]);
                        if status_buf.len() >= 4096 {
                            break;
                        }
                    }
                    unsafe {
                        libc::close(read_fd);
                    }
                    let mut wstatus: libc::c_int = 0;
                    unsafe {
                        libc::waitpid(pid, &mut wstatus, 0);
                    }
                    if status_buf.first() == Some(&b'O') {
                        unsafe { libc::_exit(0) };
                    }
                    let message = if status_buf.first() == Some(&b'E') && status_buf.len() > 1 {
                        String::from_utf8_lossy(&status_buf[1..]).into_owned()
                    } else {
                        "niri-clipboard background helper exited before claiming selection"
                            .to_string()
                    };
                    eprintln!("{message}");
                    unsafe { libc::_exit(1) };
                }
                unsafe {
                    libc::close(read_fd);
                }
                let write_status = |fd: libc::c_int, payload: &[u8]| {
                    let mut written = 0usize;
                    while written < payload.len() {
                        // SAFETY: slice pointer is valid for remaining bytes.
                        let n = unsafe {
                            libc::write(
                                fd,
                                payload[written..].as_ptr().cast::<libc::c_void>(),
                                payload.len() - written,
                            )
                        };
                        if n < 0 {
                            if io::Error::last_os_error().kind() == io::ErrorKind::Interrupted {
                                continue;
                            }
                            break;
                        }
                        written += n as usize;
                    }
                };
                if unsafe { libc::daemon(0, 0) } != 0 {
                    let msg = format!("Edaemon() failed: {}", io::Error::last_os_error());
                    write_status(write_fd, msg.as_bytes());
                    unsafe {
                        libc::close(write_fd);
                        libc::_exit(1);
                    }
                }
                let prepared = match options.prepare_copy_multi(sources) {
                    Ok(prepared) => prepared,
                    Err(error) => {
                        let msg = format!("E{error}");
                        write_status(write_fd, msg.as_bytes());
                        unsafe {
                            libc::close(write_fd);
                            libc::_exit(1);
                        }
                    }
                };
                write_status(write_fd, b"O");
                unsafe {
                    libc::close(write_fd);
                }
                prepared.serve()?;
            }
        }
        _ => bail!("usage: niri-clipboard snapshot | offer (JSON on stdin)"),
    }
    Ok(())
}
