// Prevents additional console window on Windows in release, DO NOT REMOVE!!
#![cfg_attr(not(debug_assertions), windows_subsystem = "windows")]

mod secure_storage;
mod updater;

use ssh2::{Session, Channel};
use std::collections::HashMap;
use std::io::{Read, Write};
use std::net::TcpStream;
use std::path::Path;
use std::sync::Arc;
use parking_lot::Mutex;
use once_cell::sync::Lazy;
use serde::{Deserialize, Serialize};
use tauri::{WebviewWindow, Emitter};
use std::thread;
use std::time::Duration;

// Use portable-pty for all platforms (cross-platform PTY support)
use portable_pty::{CommandBuilder, PtySize, native_pty_system, PtyPair, Child};

// PTY Session enum - supports both SSH and local PTY
enum PtySessionType {
    Ssh {
        session: Session,
        channel: Option<Channel>,
    },
    NativeSsh {
        pty_pair: Arc<Mutex<PtyPair>>,
        writer: Arc<Mutex<Box<dyn Write + Send>>>,
        #[allow(dead_code)]
        child: Box<dyn Child + Send>,
    },
    Local {
        pty_pair: Arc<Mutex<PtyPair>>,
        writer: Arc<Mutex<Box<dyn Write + Send>>>,
        #[allow(dead_code)]
        child: Box<dyn Child + Send>,
    },
}

// PTY Session structure
struct PtySession {
    session_type: PtySessionType,
}

// Global PTY sessions storage
static PTY_SESSIONS: Lazy<Arc<Mutex<HashMap<String, Arc<Mutex<PtySession>>>>>> =
    Lazy::new(|| Arc::new(Mutex::new(HashMap::new())));

#[derive(Debug, Serialize, Deserialize)]
struct ConnectionParams {
    session_id: String,
    host: String,
    port: u16,
    username: String,
    password: Option<String>,
    ssh_key_path: Option<String>,
    ssh_key_content: Option<String>,
    ssh_key_passphrase: Option<String>,
}

#[derive(Debug, Serialize, Deserialize)]
struct PtyWriteParams {
    session_id: String,
    data: String,
}

#[derive(Debug, Serialize, Deserialize)]
struct PtyResizeParams {
    session_id: String,
    cols: u32,
    rows: u32,
}

/// How the system `ssh` client should authenticate.
enum NativeAuth {
    /// Private key file (`ssh -i <path>`), no interactive prompts.
    KeyFile(String),
    /// Password typed automatically when OpenSSH shows its password prompt.
    Password(String),
}

/// True when the output tail ends with an OpenSSH password / keyboard-interactive prompt,
/// e.g. "a@host's password: " or "Password: ".
fn is_password_prompt(tail: &str) -> bool {
    let t = tail.trim_end().to_lowercase();
    t.ends_with("password:")
}

/// Whether a usable OpenSSH client is on PATH (ships with Windows 10+, macOS and most Linux).
fn system_ssh_available() -> bool {
    let mut cmd = std::process::Command::new("ssh");
    cmd.arg("-V")
        .stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null());
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        const CREATE_NO_WINDOW: u32 = 0x0800_0000;
        cmd.creation_flags(CREATE_NO_WINDOW);
    }
    cmd.status().map(|s| s.success()).unwrap_or(false)
}

/// Build the argument list for the system `ssh` client.
fn native_ssh_args(params: &ConnectionParams, auth: &NativeAuth) -> Vec<String> {
    let mut args = vec![
        format!("{}@{}", params.username, params.host),
        "-p".to_string(),
        params.port.to_string(),
        "-o".to_string(),
        "ServerAliveInterval=30".to_string(),
        "-o".to_string(),
        "ServerAliveCountMax=3".to_string(),
        "-o".to_string(),
        "TCPKeepAlive=yes".to_string(),
    ];
    match auth {
        NativeAuth::KeyFile(key_path) => {
            args.extend([
                "-i".to_string(),
                key_path.clone(),
                "-o".to_string(),
                "StrictHostKeyChecking=no".to_string(),
                "-o".to_string(),
                "BatchMode=yes".to_string(),
            ]);
        }
        NativeAuth::Password(_) => {
            args.extend([
                "-o".to_string(),
                "StrictHostKeyChecking=accept-new".to_string(),
                "-o".to_string(),
                "PreferredAuthentications=password,keyboard-interactive".to_string(),
                "-o".to_string(),
                "PubkeyAuthentication=no".to_string(),
                "-o".to_string(),
                "NumberOfPasswordPrompts=1".to_string(),
            ]);
        }
    }
    args
}

// Native SSH Connection (uses system ssh command). Used for key files on Windows and as a
// fallback whenever libssh2 cannot negotiate with the server (e.g. OpenSSH 10 servers that
// only offer curve25519 / ML-KEM key exchange, which the Windows libssh2 build lacks).
async fn connect_with_native_ssh(params: ConnectionParams, window: WebviewWindow, auth: NativeAuth) -> Result<String, String> {
    let cmd_args = native_ssh_args(&params, &auth);
    let mut pending_password = match auth {
        NativeAuth::Password(p) => Some(p),
        NativeAuth::KeyFile(_) => None,
    };

    // Create PTY
    let pty_system = portable_pty::native_pty_system();
    let pty_pair = pty_system.openpty(portable_pty::PtySize {
        rows: 24,
        cols: 80,
        pixel_width: 0,
        pixel_height: 0,
    }).map_err(|e| format!("Failed to create PTY: {}", e))?;

    // Spawn SSH command
    let mut cmd = portable_pty::CommandBuilder::new("ssh");
    for arg in cmd_args {
        cmd.arg(arg);
    }
    cmd.env("TERM", "xterm-256color");

    let child = pty_pair
        .slave
        .spawn_command(cmd)
        .map_err(|e| format!("Failed to spawn SSH: {}", e))?;

    let reader = pty_pair.master.try_clone_reader()
        .map_err(|e| format!("Failed to clone PTY reader: {}", e))?;
    let writer = pty_pair.master.take_writer()
        .map_err(|e| format!("Failed to get PTY writer: {}", e))?;

    let pty_pair_arc = Arc::new(Mutex::new(pty_pair));
    let writer_arc = Arc::new(Mutex::new(writer));

    let pty_session = Arc::new(Mutex::new(PtySession {
        session_type: PtySessionType::NativeSsh {
            pty_pair: pty_pair_arc.clone(),
            writer: writer_arc.clone(),
            child,
        },
    }));

    PTY_SESSIONS.lock().insert(params.session_id.clone(), pty_session.clone());

    // Start background thread to stream output
    let session_id_clone = params.session_id.clone();
    let window_clone = window.clone();
    let pty_session_clone = pty_session.clone();
    let writer_for_auth = writer_arc.clone();
    let username = params.username.clone();
    thread::spawn(move || {
        let mut buf = [0u8; 8192];
        let mut reader = reader;
        // Recent output, used to detect the password prompt even if it arrives in pieces.
        let mut prompt_tail = String::new();
        // Set when ssh reports a failure that retrying cannot fix (wrong password, changed host key).
        let mut fatal_error: Option<String> = None;
        let emit_disconnect = |fatal_error: &Option<String>, fallback: String| {
            let (error, fatal) = match fatal_error {
                Some(msg) => (msg.clone(), true),
                None => (fallback, false),
            };
            let _ = window_clone.emit("pty-disconnect", serde_json::json!({
                "session_id": session_id_clone,
                "error": error,
                "fatal": fatal
            }));
        };
        loop {
            // Check if child process has exited
            {
                let mut session = pty_session_clone.lock();
                if let PtySessionType::NativeSsh { child, .. } = &mut session.session_type {
                    if let Ok(Some(_exit_status)) = child.try_wait() {
                        // Child process exited - emit disconnect
                        emit_disconnect(&fatal_error, "Connection closed by remote host".to_string());
                        break;
                    }
                }
            }

            match reader.read(&mut buf) {
                Ok(n) if n > 0 => {
                    let mut data = String::from_utf8_lossy(&buf[0..n]).to_string();

                    // Answer the password prompt automatically (once) and hide the prompt line.
                    if pending_password.is_some() {
                        prompt_tail.push_str(&data);
                        if prompt_tail.len() > 512 {
                            let cut = prompt_tail.len() - 512;
                            let cut = (cut..prompt_tail.len()).find(|i| prompt_tail.is_char_boundary(*i)).unwrap_or(0);
                            prompt_tail.drain(..cut);
                        }
                        if is_password_prompt(&prompt_tail) {
                            if let Some(password) = pending_password.take() {
                                let mut w = writer_for_auth.lock();
                                let _ = w.write_all(password.as_bytes());
                                let _ = w.write_all(b"\r");
                                let _ = w.flush();
                            }
                            prompt_tail.clear();
                            // Drop the prompt text from what the user sees.
                            data = match data.rfind(|c| c == '\n') {
                                Some(idx) => data[..=idx].to_string(),
                                None => String::new(),
                            };
                            if data.is_empty() {
                                continue;
                            }
                        }
                    }

                    if fatal_error.is_none() {
                        if data.contains("Permission denied") {
                            fatal_error = Some(format!(
                                "Authentication failed for user '{}'. Check the username and password.",
                                username
                            ));
                        } else if data.contains("Host key verification failed")
                            || data.contains("REMOTE HOST IDENTIFICATION HAS CHANGED") {
                            fatal_error = Some(
                                "Host key verification failed: the server's host key changed. Remove the old entry from ~/.ssh/known_hosts if this is expected.".to_string()
                            );
                        }
                    }

                    // Check if output contains SSH disconnect messages (be more lenient with pattern)
                    if data.contains("closed by remote host") ||
                       data.contains("Connection closed") ||
                       data.contains("Connection reset") {
                        println!("[DEBUG] Detected SSH disconnect message in output: {}", data.trim());
                        let _ = window_clone.emit("pty-output", serde_json::json!({
                            "session_id": session_id_clone,
                            "data": data
                        }));
                        // Give time for the output to be displayed, then emit disconnect
                        thread::sleep(Duration::from_millis(100));
                        emit_disconnect(&fatal_error, "Connection closed by remote host".to_string());
                        println!("[DEBUG] Disconnect event emitted after detecting close message");
                        break;
                    }

                    let _ = window_clone.emit("pty-output", serde_json::json!({
                        "session_id": session_id_clone,
                        "data": data
                    }));
                },
                Ok(_) => {
                    // EOF - SSH process terminated or connection closed
                    emit_disconnect(&fatal_error, "Connection closed by remote host".to_string());
                    break;
                },
                Err(e) if e.kind() == std::io::ErrorKind::WouldBlock => {
                    thread::sleep(Duration::from_millis(10));
                    continue;
                },
                Err(e) => {
                    emit_disconnect(&fatal_error, format!("Connection lost: {}", e));
                    break;
                }
            }
        }
    });

    Ok("Connected via native SSH".to_string())
}

#[tauri::command]
async fn pty_connect(params: ConnectionParams, window: WebviewWindow) -> Result<String, String> {
    // On Windows, key files go straight to the system ssh client for better key compatibility.
    // This must happen before the libssh2 handshake, which can fail on modern servers.
    #[cfg(windows)]
    {
        if let Some(key_path) = params.ssh_key_path.clone() {
            if !Path::new(&key_path).exists() {
                return Err(format!("SSH key file not found: {}", key_path));
            }
            return connect_with_native_ssh(params, window, NativeAuth::KeyFile(key_path)).await;
        }
    }

    let tcp = TcpStream::connect(format!("{}:{}", params.host, params.port))
        .map_err(|e| format!("Failed to connect to {}:{} - {}", params.host, params.port, e))?;

    let mut sess = Session::new()
        .map_err(|e| format!("Failed to create SSH session: {}", e))?;

    sess.set_tcp_stream(tcp);
    if let Err(e) = sess.handshake() {
        // libssh2 could not negotiate (typically "Unable to exchange encryption keys" against
        // OpenSSH 9.x/10.x servers that only allow curve25519 / ML-KEM). The system OpenSSH
        // client supports these, so fall back to it.
        let handshake_err = format!("SSH handshake failed: {}", e);
        if !system_ssh_available() {
            return Err(format!(
                "{}\nThe server requires newer encryption than the built-in SSH engine supports, \
                and no system OpenSSH client was found. Install the Windows \"OpenSSH Client\" optional feature.",
                handshake_err
            ));
        }
        println!("[DEBUG] {} - falling back to system ssh client", handshake_err);
        let auth = if let Some(key_path) = params.ssh_key_path.clone() {
            NativeAuth::KeyFile(key_path)
        } else if let Some(password) = params.password.clone() {
            NativeAuth::Password(password)
        } else {
            return Err("No authentication method provided. Please configure a password or SSH key.".to_string());
        };
        return connect_with_native_ssh(params, window, auth).await;
    }

    // Set keepalive to prevent connection timeout (send keepalive every 60 seconds)
    sess.set_keepalive(true, 60);

    // Authentication - Try key file path first, then key content, then password
    if let Some(ref key_path) = params.ssh_key_path {
        // Verify the key file exists
        if !Path::new(key_path).exists() {
            return Err(format!("SSH key file not found: {}", key_path));
        }

        let passphrase = params.ssh_key_passphrase.as_deref();

        // Generate public key file path (libssh2 needs it for some key types)
        let pub_key_path = format!("{}.pub", key_path);
        let pub_key_exists = Path::new(&pub_key_path).exists();

        // If public key doesn't exist, generate it
        if !pub_key_exists {
            let output = std::process::Command::new("ssh-keygen")
                .arg("-y")
                .arg("-f")
                .arg(key_path)
                .output();

            if let Ok(out) = output {
                if out.status.success() {
                    std::fs::write(&pub_key_path, out.stdout).ok();
                }
            }
        }

        // Try with public key file first, fall back to None
        let pub_key_opt = if Path::new(&pub_key_path).exists() {
            Some(Path::new(&pub_key_path))
        } else {
            None
        };

        let auth_result = sess.userauth_pubkey_file(
            &params.username,
            pub_key_opt,
            Path::new(key_path),
            passphrase,
        );

        if let Err(e) = auth_result {
            let code = e.code();
            let msg = e.message();

            // Check if this is an ed25519 key (common issue on Windows)
            let is_ed25519 = if let Some(pub_key) = pub_key_opt {
                std::fs::read_to_string(pub_key)
                    .ok()
                    .map(|content| content.contains("ssh-ed25519"))
                    .unwrap_or(false)
            } else {
                false
            };

            let error_msg = if is_ed25519 {
                format!(
                    "ED25519 key authentication failed. Windows libssh2 has limited ed25519 support.\n\
                    \nWorkaround: Generate an RSA key instead:\n  \
                    ssh-keygen -t rsa -b 4096 -f mykey\n\
                    \nThen import the RSA key into NebulaTerm.\n\
                    \nTechnical error: [{}] {}",
                    code, msg
                )
            } else {
                format!(
                    "SSH key file authentication failed for '{}':\n[{}] {}\n\
                    \nTroubleshooting:\n\
                    - Ensure the public key is added to the server's ~/.ssh/authorized_keys\n\
                    - Verify the key has the correct permissions\n\
                    - Try using an RSA key if using ed25519",
                    key_path, code, msg
                )
            };

            return Err(error_msg);
        }
    } else if let Some(ref password) = params.password {
        sess.userauth_password(&params.username, password)
            .map_err(|e| format!(
                "Password authentication failed for user '{}': {}",
                params.username, e
            ))?;
    } else {
        return Err("No authentication method provided. Please configure a password or SSH key.".to_string());
    }

    if !sess.authenticated() {
        return Err("Authentication failed".to_string());
    }

    // Open PTY channel (in blocking mode first)
    let mut channel = sess.channel_session()
        .map_err(|e| format!("Failed to open channel: {}", e))?;

    // Request PTY with default terminal size (80x24)
    channel.request_pty("xterm-256color", None, Some((80, 24, 0, 0)))
        .map_err(|e| format!("Failed to request PTY: {}", e))?;

    // Start shell
    channel.shell()
        .map_err(|e| format!("Failed to start shell: {}", e))?;

    // NOW set session to non-blocking mode for async I/O in background thread
    sess.set_blocking(false);

    let pty_session = Arc::new(Mutex::new(PtySession {
        session_type: PtySessionType::Ssh {
            session: sess,
            channel: Some(channel),
        },
    }));

    // Store session
    PTY_SESSIONS.lock().insert(params.session_id.clone(), pty_session.clone());

    // Start background thread to stream output
    let session_id_clone = params.session_id.clone();
    let window_clone = window.clone();
    thread::spawn(move || {
        let mut buffer = vec![0u8; 32768]; // Even larger buffer (32KB)
        let mut last_keepalive = std::time::Instant::now();
        let keepalive_interval = Duration::from_secs(30);

        loop {
            // Check if session still exists and get Arc clone with minimal lock time
            let pty_session_arc = {
                let sessions = PTY_SESSIONS.lock();
                if let Some(arc) = sessions.get(&session_id_clone) {
                    arc.clone()
                } else {
                    break;
                }
            };

            // Automatically send SSH keepalive every 30 seconds to prevent idle disconnects
            if last_keepalive.elapsed() >= keepalive_interval {
                let mut pty = pty_session_arc.lock();
                if let PtySessionType::Ssh { session, .. } = &mut pty.session_type {
                    session.set_blocking(true);
                    let _ = session.keepalive_send();
                    session.set_blocking(false);
                    println!("[DEBUG] Auto keepalive sent for session: {}", session_id_clone);
                }
                last_keepalive = std::time::Instant::now();
            }

            // Check if channel is at EOF BEFORE trying to read
            {
                let mut pty = pty_session_arc.lock();
                if let PtySessionType::Ssh { channel, .. } = &mut pty.session_type {
                    if let Some(ref ch) = channel {
                        if ch.eof() {
                            // Channel reached EOF - connection closed
                            println!("[DEBUG] SSH channel EOF detected (pre-read check) for session: {}", session_id_clone);
                            let _ = window_clone.emit("pty-disconnect", serde_json::json!({
                                "session_id": session_id_clone,
                                "error": "Connection closed by remote host"
                            }));
                            println!("[DEBUG] Disconnect event emitted, exiting thread");
                            return;
                        }
                    }
                }
            }

            // Continuously drain until WouldBlock
            loop {
                let bytes_read = {
                    let mut pty = pty_session_arc.lock();
                    match &mut pty.session_type {
                        PtySessionType::Ssh { channel, .. } => {
                            if let Some(ref mut ch) = channel {
                                match ch.read(&mut buffer) {
                                    Ok(n) => n,
                                    Err(ref e) if e.kind() == std::io::ErrorKind::WouldBlock => {
                                        // No more data available right now
                                        break;
                                    },
                                    Err(e) => {
                                        // Connection error - emit disconnect event
                                        let _ = window_clone.emit("pty-disconnect", serde_json::json!({
                                            "session_id": session_id_clone,
                                            "error": format!("Connection lost: {}", e)
                                        }));
                                        return; // Exit thread on error
                                    }
                                }
                            } else {
                                return; // Exit thread if no channel
                            }
                        },
                        _ => {
                            // Local PTY types don't use this thread
                            return;
                        }
                    }
                };

                if bytes_read > 0 {
                    let data = String::from_utf8_lossy(&buffer[..bytes_read]).to_string();
                    let _ = window_clone.emit("pty-output", serde_json::json!({
                        "session_id": session_id_clone,
                        "data": data
                    }));
                } else {
                    // EOF - remote side closed the connection
                    println!("[DEBUG] SSH read returned 0 bytes (EOF) for session: {}", session_id_clone);
                    let _ = window_clone.emit("pty-disconnect", serde_json::json!({
                        "session_id": session_id_clone,
                        "error": "Connection closed by remote host"
                    }));
                    println!("[DEBUG] Disconnect event emitted from read EOF, exiting thread");
                    return; // Exit thread on EOF
                }
            }

            // Check if channel is at EOF after draining
            {
                let mut pty = pty_session_arc.lock();
                if let PtySessionType::Ssh { channel, .. } = &mut pty.session_type {
                    if let Some(ref ch) = channel {
                        let is_eof = ch.eof();
                        println!("[DEBUG] SSH channel EOF check: {}", is_eof);
                        if is_eof {
                            // Channel reached EOF - connection closed
                            println!("[DEBUG] Emitting pty-disconnect event for session: {}", session_id_clone);
                            let _ = window_clone.emit("pty-disconnect", serde_json::json!({
                                "session_id": session_id_clone,
                                "error": "Connection closed by remote host"
                            }));
                            println!("[DEBUG] Disconnect event emitted, exiting thread");
                            return;
                        }
                    }
                }
            }

            // Sleep briefly after draining all available data
            thread::sleep(Duration::from_millis(10));
        }
    });

    Ok(format!("Connected to {}@{}:{}", params.username, params.host, params.port))
}

#[derive(Debug, Serialize, Deserialize)]
struct LocalPtyParams {
    session_id: String,
    cols: u16,
    rows: u16,
}

// Cross-platform local PTY implementation using portable-pty
#[tauri::command]
async fn pty_connect_local(params: LocalPtyParams, window: WebviewWindow) -> Result<String, String> {
    let pty_system = native_pty_system();

    let pty_pair = pty_system
        .openpty(PtySize {
            rows: params.rows,
            cols: params.cols,
            pixel_width: 0,
            pixel_height: 0,
        })
        .map_err(|e| format!("Failed to open PTY: {}", e))?;

    // Spawn shell (cmd.exe on Windows, default shell on Unix)
    let shell = if cfg!(windows) {
        "cmd.exe"
    } else {
        std::env::var("SHELL").unwrap_or_else(|_| "/bin/sh".to_string()).leak() as &str
    };

    let mut cmd = CommandBuilder::new(shell);
    cmd.cwd(std::env::current_dir().map_err(|e| format!("Failed to get current dir: {}", e))?);

    let child = pty_pair
        .slave
        .spawn_command(cmd)
        .map_err(|e| format!("Failed to spawn shell: {}", e))?;

    // Extract writer once and store it
    let writer = pty_pair.master.take_writer()
        .map_err(|e| format!("Failed to take writer: {}", e))?;
    let writer_arc = Arc::new(Mutex::new(writer));

    let pty_arc = Arc::new(Mutex::new(pty_pair));

    let pty_session = Arc::new(Mutex::new(PtySession {
        session_type: PtySessionType::Local {
            pty_pair: pty_arc.clone(),
            writer: writer_arc,
            child: child,
        },
    }));

    // Store session
    PTY_SESSIONS.lock().insert(params.session_id.clone(), pty_session.clone());

    // Start background thread to stream output
    let session_id_clone = params.session_id.clone();
    let window_clone = window.clone();

    // Get a reader from the master PTY
    let mut reader = {
        let pty_pair = pty_arc.lock();
        pty_pair.master.try_clone_reader()
            .map_err(|e| format!("Failed to clone reader: {}", e))?
    };

    let pty_session_clone = pty_session.clone();
    thread::spawn(move || {
        let mut buffer = vec![0u8; 8192];

        loop {
            // Check if session still exists
            {
                let sessions = PTY_SESSIONS.lock();
                if !sessions.contains_key(&session_id_clone) {
                    break;
                }
            }

            // Check if child process has exited
            {
                let mut session = pty_session_clone.lock();
                if let PtySessionType::Local { child, .. } = &mut session.session_type {
                    if let Ok(Some(_exit_status)) = child.try_wait() {
                        // Child process exited - emit disconnect
                        let _ = window_clone.emit("pty-disconnect", serde_json::json!({
                            "session_id": session_id_clone,
                            "error": "Shell process has exited"
                        }));
                        break;
                    }
                }
            }

            let read_result = reader.read(&mut buffer);

            match read_result {
                Ok(0) => {
                    let _ = window_clone.emit("pty-disconnect", serde_json::json!({
                        "session_id": session_id_clone,
                        "error": "Shell process has exited"
                    }));
                    break;
                },
                Ok(bytes_read) => {
                    let text = String::from_utf8_lossy(&buffer[..bytes_read]).to_string();
                    let _ = window_clone.emit("pty-output", serde_json::json!({
                        "session_id": session_id_clone,
                        "data": text
                    }));
                },
                Err(e) if e.kind() == std::io::ErrorKind::WouldBlock => {
                    // No data available, sleep briefly
                    thread::sleep(Duration::from_millis(10));
                },
                Err(e) => {
                    let _ = window_clone.emit("pty-disconnect", serde_json::json!({
                        "session_id": session_id_clone,
                        "error": format!("Local PTY error: {}", e)
                    }));
                    break;
                }
            }
        }
    });

    Ok("Local terminal connected".to_string())
}

#[tauri::command]
async fn pty_write(params: PtyWriteParams) -> Result<(), String> {
    let sessions = PTY_SESSIONS.lock();
    let pty_session = sessions.get(&params.session_id)
        .ok_or_else(|| "Session not found. Please connect first.".to_string())?;

    let mut pty = pty_session.lock();
    match &mut pty.session_type {
        PtySessionType::Ssh { channel, .. } => {
            if let Some(ref mut ch) = channel {
                ch.write_all(params.data.as_bytes())
                    .map_err(|e| format!("Failed to write to PTY: {}", e))?;
                ch.flush()
                    .map_err(|e| format!("Failed to flush PTY: {}", e))?;
                Ok(())
            } else {
                Err("Channel not available".to_string())
            }
        },
        PtySessionType::NativeSsh { writer, .. } => {
            let mut w = writer.lock();
            w.write_all(params.data.as_bytes())
                .map_err(|e| format!("Failed to write to PTY: {}", e))?;
            w.flush()
                .map_err(|e| format!("Failed to flush PTY: {}", e))?;
            Ok(())
        },
        PtySessionType::Local { writer, .. } => {
            let mut w = writer.lock();
            w.write_all(params.data.as_bytes())
                .map_err(|e| format!("Failed to write to PTY: {}", e))?;
            Ok(())
        }
    }
}

#[tauri::command]
async fn pty_resize(params: PtyResizeParams) -> Result<(), String> {
    let sessions = PTY_SESSIONS.lock();
    let pty_session = sessions.get(&params.session_id)
        .ok_or_else(|| "Session not found. Please connect first.".to_string())?;

    let mut pty = pty_session.lock();
    match &mut pty.session_type {
        PtySessionType::Ssh { channel, .. } => {
            if let Some(ref mut ch) = channel {
                ch.request_pty_size(params.cols, params.rows, None, None)
                    .map_err(|e| format!("Failed to resize PTY: {}", e))?;
                Ok(())
            } else {
                Err("Channel not available".to_string())
            }
        },
        PtySessionType::NativeSsh { pty_pair, .. } => {
            let pair = pty_pair.lock();
            pair.master.resize(PtySize {
                rows: params.rows as u16,
                cols: params.cols as u16,
                pixel_width: 0,
                pixel_height: 0,
            }).map_err(|e| format!("Failed to resize PTY: {}", e))?;
            Ok(())
        },
        PtySessionType::Local { pty_pair, .. } => {
            let pair = pty_pair.lock();
            pair.master.resize(PtySize {
                rows: params.rows as u16,
                cols: params.cols as u16,
                pixel_width: 0,
                pixel_height: 0,
            }).map_err(|e| format!("Failed to resize PTY: {}", e))?;
            Ok(())
        }
    }
}

#[tauri::command]
async fn pty_disconnect(session_id: String) -> Result<String, String> {
    let mut sessions = PTY_SESSIONS.lock();

    if let Some(pty_session) = sessions.remove(&session_id) {
        let mut pty = pty_session.lock();
        match &mut pty.session_type {
            PtySessionType::Ssh { session, channel } => {
                if let Some(mut ch) = channel.take() {
                    let _ = ch.close();
                    let _ = ch.wait_close();
                }
                let _ = session.disconnect(None, "Client disconnecting", None);
            },
            PtySessionType::NativeSsh { .. } => {
                // Native SSH PTY will be cleaned up when dropped
            },
            PtySessionType::Local { .. } => {
                // Local PTY will be cleaned up when dropped
            }
        }
        Ok("Disconnected successfully".to_string())
    } else {
        Err("Session not found".to_string())
    }
}

#[tauri::command]
async fn pty_check_connection(session_id: String) -> Result<bool, String> {
    let sessions = PTY_SESSIONS.lock();
    Ok(sessions.contains_key(&session_id))
}

#[tauri::command]
async fn pty_keepalive(session_id: String) -> Result<String, String> {
    let pty_session_arc = {
        let sessions = PTY_SESSIONS.lock();
        sessions.get(&session_id)
            .ok_or_else(|| "Session not found".to_string())?
            .clone()
    };

    let mut pty = pty_session_arc.lock();
    match &mut pty.session_type {
        PtySessionType::Ssh { session, .. } => {
            // Temporarily set blocking for keepalive
            session.set_blocking(true);
            let result = session.keepalive_send()
                .map_err(|e| format!("Failed to send keepalive: {}", e));
            session.set_blocking(false);
            result?;
            Ok("Keepalive sent".to_string())
        },
        PtySessionType::NativeSsh { .. } => {
            Ok("Native SSH handles keepalive automatically".to_string())
        },
        PtySessionType::Local { .. } => {
            Ok("Local terminal does not need keepalive".to_string())
        }
    }
}

// SSH Key Storage

// Helper function to normalize SSH key content
// Accepts keys with or without headers/footers and ensures proper format
fn normalize_ssh_key(key_content: &str) -> Result<String, String> {
    let trimmed = key_content.trim();
    
    // If key already has headers, return as-is
    if trimmed.starts_with("-----BEGIN") {
        return Ok(trimmed.to_string());
    }
    
    // Key without headers - need to detect type and add appropriate headers
    // Check for common key type indicators in the base64 content
    let lines: Vec<&str> = trimmed.lines().collect();
    if lines.is_empty() {
        return Err("Empty key content".to_string());
    }
    
    // Default to RSA if we can't determine the type
    // Most SSH keys are RSA, and the header will be corrected during use
    let header = "-----BEGIN RSA PRIVATE KEY-----";
    let footer = "-----END RSA PRIVATE KEY-----";
    
    // Reconstruct key with headers
    let mut result = String::new();
    result.push_str(header);
    result.push('\n');
    result.push_str(trimmed);
    if !trimmed.ends_with('\n') {
        result.push('\n');
    }
    result.push_str(footer);
    
    Ok(result)
}

#[tauri::command]
async fn save_ssh_key_to_file(key_id: String, key_content: String) -> Result<String, String> {
    // Get the executable's directory for portable key storage
    let exe_path = std::env::current_exe()
        .map_err(|e| format!("Failed to get executable path: {}", e))?;

    let app_dir = exe_path.parent()
        .ok_or("Failed to get executable parent directory")?;

    // Create ssh_keys directory if it doesn't exist
    let keys_dir = app_dir.join("ssh_keys");
    std::fs::create_dir_all(&keys_dir)
        .map_err(|e| format!("Failed to create ssh_keys directory: {}", e))?;

    // Save key to file
    let key_file_path = keys_dir.join(format!("{}.key", key_id));

    // Normalize key content: ensure it has proper headers/footers
    let normalized_content = normalize_ssh_key(&key_content)?;

    // Write the key file directly - ssh2 library supports both OpenSSH and PEM formats
    std::fs::write(&key_file_path, &normalized_content)
        .map_err(|e| format!("Failed to write key file: {}", e))?;

    // Set restrictive permissions on Unix systems
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let mut perms = std::fs::metadata(&key_file_path)
            .map_err(|e| format!("Failed to get file metadata: {}", e))?
            .permissions();
        perms.set_mode(0o600); // rw------- (owner read/write only)
        std::fs::set_permissions(&key_file_path, perms)
            .map_err(|e| format!("Failed to set file permissions: {}", e))?;
    }

    // Set restrictive permissions on Windows
    #[cfg(windows)]
    {
        use std::process::Command;

        // Get current username
        let username = std::env::var("USERNAME")
            .map_err(|e| format!("Failed to get USERNAME: {}", e))?;

        // Use icacls to set proper permissions:
        // 1. Remove inheritance
        // 2. Remove all existing permissions
        // 3. Grant only current user Full Control
        let output = Command::new("icacls")
            .arg(&key_file_path)
            .arg("/inheritance:r")
            .arg("/grant:r")
            .arg(format!("{}:(F)", username))
            .output()
            .map_err(|e| format!("Failed to execute icacls: {}", e))?;

        if !output.status.success() {
            return Err(format!(
                "Failed to set file permissions: {}",
                String::from_utf8_lossy(&output.stderr)
            ));
        }
    }

    Ok(key_file_path.to_string_lossy().to_string())
}

#[tauri::command]
async fn read_ssh_key_file(file_path: String) -> Result<String, String> {
    // Read the key file content
    let content = std::fs::read_to_string(&file_path)
        .map_err(|e| format!("Failed to read key file: {}", e))?;
    
    Ok(content)
}

#[tauri::command]
async fn delete_ssh_key_file(key_id: String) -> Result<(), String> {
    let exe_path = std::env::current_exe()
        .map_err(|e| format!("Failed to get executable path: {}", e))?;

    let app_dir = exe_path.parent()
        .ok_or("Failed to get executable parent directory")?;

    let key_file_path = app_dir.join("ssh_keys").join(format!("{}.key", key_id));

    if key_file_path.exists() {
        std::fs::remove_file(&key_file_path)
            .map_err(|e| format!("Failed to delete key file: {}", e))?;
    }

    Ok(())
}

// Secure Storage Commands

#[tauri::command]
async fn init_secure_storage(_app: tauri::AppHandle) -> Result<(), String> {
    // Get the executable's directory for portable database storage
    let exe_path = std::env::current_exe()
        .map_err(|e| format!("Failed to get executable path: {}", e))?;

    let app_dir = exe_path.parent()
        .ok_or("Failed to get executable parent directory")?;

    let data_dir = app_dir.join("data");
    std::fs::create_dir_all(&data_dir)
        .map_err(|e| format!("Failed to create data directory: {}", e))?;

    let db_path = data_dir.join("nebulaterm.db");
    secure_storage::init_database(db_path)?;
    Ok(())
}

#[tauri::command]
async fn has_master_password() -> Result<bool, String> {
    secure_storage::with_database(|db| {
        db.has_master_password()
            .map_err(|e| format!("Database error: {}", e))
    })
}

#[tauri::command]
async fn set_master_password(password: String) -> Result<(), String> {
    secure_storage::with_database(|db| {
        db.set_master_password(&password)
    })
}

#[tauri::command]
async fn unlock_database(password: String) -> Result<(), String> {
    secure_storage::with_database(|db| {
        db.unlock(&password)
    })
}

#[tauri::command]
async fn is_database_unlocked() -> Result<bool, String> {
    secure_storage::with_database(|db| {
        Ok(db.is_unlocked())
    })
}

#[derive(Debug, Serialize, Deserialize)]
struct StoreCredentialParams {
    id: String,
    name: String,
    username: Option<String>,
    password: Option<String>,
    ssh_key_path: Option<String>,
    passphrase: Option<String>,
}

#[tauri::command]
async fn store_credential(params: StoreCredentialParams) -> Result<(), String> {
    secure_storage::with_database(|db| {
        db.store_credential(
            &params.id,
            &params.name,
            params.username.as_deref(),
            params.password.as_deref(),
            params.ssh_key_path.as_deref(),
            params.passphrase.as_deref(),
        )
    })
}

#[derive(Debug, Serialize, Deserialize)]
struct DecryptedCredential {
    name: String,
    username: Option<String>,
    password: Option<String>,
    ssh_key_path: Option<String>,
    passphrase: Option<String>,
}

#[tauri::command]
async fn get_credential(id: String) -> Result<DecryptedCredential, String> {
    secure_storage::with_database(|db| {
        let stored = db.get_credential(&id)?;

        let password = db.decrypt_password(stored.password_encrypted)?;
        let passphrase = db.decrypt_password(stored.passphrase_encrypted)?;

        Ok(DecryptedCredential {
            name: stored.name,
            username: stored.username,
            password,
            ssh_key_path: stored.ssh_key_path,
            passphrase,
        })
    })
}

#[tauri::command]
async fn delete_credential(id: String) -> Result<(), String> {
    secure_storage::with_database(|db| {
        db.delete_credential(&id)
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json;

    // 1. ConnectionParams deserializes with all optional fields missing (become None)
    #[test]
    fn test_connection_params_all_optionals_missing() {
        let json = r#"{
            "session_id": "sess-1",
            "host": "example.com",
            "port": 22,
            "username": "root"
        }"#;
        let p: ConnectionParams = serde_json::from_str(json).expect("deserialization failed");
        assert_eq!(p.session_id, "sess-1");
        assert_eq!(p.host, "example.com");
        assert_eq!(p.port, 22);
        assert_eq!(p.username, "root");
        assert!(p.password.is_none());
        assert!(p.ssh_key_path.is_none());
        assert!(p.ssh_key_content.is_none());
        assert!(p.ssh_key_passphrase.is_none());
    }

    // 2. ConnectionParams deserializes when password is provided
    #[test]
    fn test_connection_params_with_password() {
        let json = r#"{
            "session_id": "sess-2",
            "host": "server.local",
            "port": 2222,
            "username": "admin",
            "password": "s3cr3t"
        }"#;
        let p: ConnectionParams = serde_json::from_str(json).expect("deserialization failed");
        assert_eq!(p.password, Some("s3cr3t".to_string()));
        assert!(p.ssh_key_path.is_none());
    }

    // 3. ConnectionParams deserializes when ssh_key_content is provided
    #[test]
    fn test_connection_params_with_ssh_key_content() {
        let json = r#"{
            "session_id": "sess-3",
            "host": "ci.example.com",
            "port": 22,
            "username": "deploy",
            "ssh_key_content": "-----BEGIN RSA PRIVATE KEY-----\n...\n-----END RSA PRIVATE KEY-----"
        }"#;
        let p: ConnectionParams = serde_json::from_str(json).expect("deserialization failed");
        assert!(p.ssh_key_content.is_some());
        assert!(p.password.is_none());
    }

    // 4. PtyWriteParams round-trips through serde_json
    #[test]
    fn test_pty_write_params_round_trip() {
        let original = PtyWriteParams {
            session_id: "session-abc".to_string(),
            data: "ls -la\r\n".to_string(),
        };
        let serialized = serde_json::to_string(&original).expect("serialization failed");
        let deserialized: PtyWriteParams = serde_json::from_str(&serialized).expect("deserialization failed");
        assert_eq!(deserialized.session_id, original.session_id);
        assert_eq!(deserialized.data, original.data);
    }

    // 5. PtyResizeParams deserializes cols and rows correctly
    #[test]
    fn test_pty_resize_params_deserializes_cols_rows() {
        let json = r#"{
            "session_id": "sess-resize",
            "cols": 132,
            "rows": 50
        }"#;
        let p: PtyResizeParams = serde_json::from_str(json).expect("deserialization failed");
        assert_eq!(p.session_id, "sess-resize");
        assert_eq!(p.cols, 132);
        assert_eq!(p.rows, 50);
    }

    // 6. LocalPtyParams deserializes with explicit cols/rows values
    #[test]
    fn test_local_pty_params_deserializes_correctly() {
        let json = r#"{
            "session_id": "local-1",
            "cols": 80,
            "rows": 24
        }"#;
        let p: LocalPtyParams = serde_json::from_str(json).expect("deserialization failed");
        assert_eq!(p.session_id, "local-1");
        assert_eq!(p.cols, 80u16);
        assert_eq!(p.rows, 24u16);
    }

    fn params(password: Option<&str>) -> ConnectionParams {
        ConnectionParams {
            session_id: "s".into(),
            host: "192.168.100.117".into(),
            port: 22,
            username: "a".into(),
            password: password.map(String::from),
            ssh_key_path: None,
            ssh_key_content: None,
            ssh_key_passphrase: None,
        }
    }

    #[test]
    fn test_detects_openssh_password_prompts() {
        assert!(is_password_prompt("a@192.168.100.117's password: "));
        assert!(is_password_prompt("\x1b]0;ssh.exe\x07Password:"));
        assert!(!is_password_prompt("Welcome to Ubuntu\r\na@qb-ub:~$ "));
        assert!(!is_password_prompt("Permission denied, please try again."));
    }

    #[test]
    fn test_native_ssh_password_args_disable_keys_and_prompt_once() {
        let args = native_ssh_args(&params(Some("pw")), &NativeAuth::Password("pw".into())).join(" ");
        assert!(args.starts_with("a@192.168.100.117 -p 22"));
        assert!(args.contains("PubkeyAuthentication=no"));
        assert!(args.contains("NumberOfPasswordPrompts=1"));
        assert!(!args.contains("BatchMode=yes"));
        // The password itself must never appear on the command line.
        assert!(!args.contains(" pw"));
    }

    #[test]
    fn test_native_ssh_key_args_use_batch_mode() {
        let args = native_ssh_args(&params(None), &NativeAuth::KeyFile("C:/k.key".into())).join(" ");
        assert!(args.contains("-i C:/k.key"));
        assert!(args.contains("BatchMode=yes"));
    }

    // 7. StoreCredentialParams deserializes with all optional fields
    #[test]
    fn test_store_credential_params_deserializes() {
        let json = r#"{
            "id": "cred-xyz",
            "name": "Production DB",
            "username": "dbadmin",
            "password": "pa$$w0rd",
            "ssh_key_path": "/home/user/.ssh/id_rsa",
            "passphrase": "keypassphrase"
        }"#;
        let p: StoreCredentialParams = serde_json::from_str(json).expect("deserialization failed");
        assert_eq!(p.id, "cred-xyz");
        assert_eq!(p.name, "Production DB");
        assert_eq!(p.username, Some("dbadmin".to_string()));
        assert_eq!(p.password, Some("pa$$w0rd".to_string()));
        assert_eq!(p.ssh_key_path, Some("/home/user/.ssh/id_rsa".to_string()));
        assert_eq!(p.passphrase, Some("keypassphrase".to_string()));
    }
}

fn main() {
    tauri::Builder::default()
        .plugin(tauri_plugin_dialog::init())
        .invoke_handler(tauri::generate_handler![
            pty_connect,
            pty_connect_local,
            pty_write,
            pty_resize,
            pty_disconnect,
            pty_check_connection,
            pty_keepalive,
            save_ssh_key_to_file,
            read_ssh_key_file,
            delete_ssh_key_file,
            init_secure_storage,
            has_master_password,
            set_master_password,
            unlock_database,
            is_database_unlocked,
            store_credential,
            get_credential,
            delete_credential,
            updater::get_app_info,
            updater::check_for_update,
            updater::install_update,
            updater::backup_user_data,
            updater::get_local_storage_backup,
            updater::open_release_page
        ])
        .run(tauri::generate_context!())
        .expect("error while running tauri application");
}
