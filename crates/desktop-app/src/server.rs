pub mod environment;
pub mod hangar;
pub mod installer;

use anyhow::{ensure, Context, Result};
use eframe::egui;
use std::{
    collections::VecDeque,
    path::{Path, PathBuf},
    process::Stdio,
    sync::{Arc, Mutex},
    time::Duration,
};
use tokio::{
    io::{AsyncRead, AsyncReadExt, AsyncWriteExt},
    process::Command,
    sync::{mpsc, oneshot},
    task::JoinHandle,
};

const OUTPUT_LINES: usize = 2_000;
const LINE_BYTES: usize = 4_096;

pub struct Server {
    commands: mpsc::Sender<String>,
    output: Arc<Mutex<VecDeque<String>>>,
    done: oneshot::Receiver<Result<()>>,
}

impl Server {
    pub fn start(
        runtime: &tokio::runtime::Runtime,
        folder: PathBuf,
        memory: u32,
        ui: egui::Context,
    ) -> Self {
        let (commands, input) = mpsc::channel(32);
        let (finish, done) = oneshot::channel();
        let output = Arc::new(Mutex::new(VecDeque::new()));
        let console = Arc::clone(&output);
        runtime.spawn(async move {
            let result = async {
                let command = java_command(&folder, memory).await?;
                run(command, input, console, ui.clone()).await
            }
            .await;
            let _ = finish.send(result);
            ui.request_repaint();
        });
        Self {
            commands,
            output,
            done,
        }
    }

    pub fn submit(&self, input: &str) -> Result<()> {
        let command = input.trim();
        let command = command.strip_prefix('/').unwrap_or(command);
        ensure!(!command.is_empty(), "Enter a Minecraft command");
        ensure!(
            command.len() <= LINE_BYTES && !command.contains(['\r', '\n', '\0']),
            "Enter one command at a time"
        );
        self.commands
            .try_send(command.to_owned())
            .context("Minecraft console input is unavailable or busy")
    }

    pub fn output(&self) -> Arc<Mutex<VecDeque<String>>> {
        Arc::clone(&self.output)
    }

    pub fn completion(&mut self) -> Option<Result<()>> {
        match self.done.try_recv() {
            Ok(result) => Some(result),
            Err(oneshot::error::TryRecvError::Empty) => None,
            Err(error) => Some(Err(error).context("Minecraft process supervisor stopped")),
        }
    }
}

async fn java_command(folder: &Path, memory: u32) -> Result<Command> {
    ensure!(
        (256..=131_072).contains(&memory),
        "Enter a RAM limit between 256 and 131072 MiB"
    );
    ensure!(
        tokio::fs::metadata(folder.join("server.jar"))
            .await
            .is_ok_and(|file| file.is_file()),
        "The selected folder must contain server.jar"
    );

    let mut command = Command::new(java().await);
    command
        .current_dir(folder)
        .arg(format!("-Xmx{memory}M"))
        .args(["-jar", "server.jar", "nogui"]);
    Ok(command)
}

async fn java() -> PathBuf {
    if let Some(home) = std::env::var_os("JAVA_HOME") {
        let binary =
            PathBuf::from(home)
                .join("bin")
                .join(if cfg!(windows) { "java.exe" } else { "java" });
        if tokio::fs::metadata(&binary)
            .await
            .is_ok_and(|meta| meta.is_file())
        {
            return binary;
        }
    }
    #[cfg(target_os = "macos")]
    {
        // Finder launches with a short PATH. Ask macOS about installed JDKs.
        if let Ok(Ok(output)) = tokio::time::timeout(
            Duration::from_secs(2),
            Command::new("/usr/libexec/java_home")
                .kill_on_drop(true)
                .output(),
        )
        .await
        {
            if output.status.success() {
                let home = String::from_utf8_lossy(&output.stdout);
                let binary = Path::new(home.trim()).join("bin/java");
                if binary.is_file() {
                    return binary;
                }
            }
        }
    }
    PathBuf::from(if cfg!(windows) { "java.exe" } else { "java" })
}

async fn run(
    mut command: Command,
    mut input: mpsc::Receiver<String>,
    output: Arc<Mutex<VecDeque<String>>>,
    ui: egui::Context,
) -> Result<()> {
    #[cfg(windows)]
    command.creation_flags(windows_sys::Win32::System::Threading::CREATE_NO_WINDOW);
    let mut child = command
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .kill_on_drop(true)
        .spawn()
        .context(
            "Could not start Java. Install the Java version required by your Minecraft server",
        )?;

    let mut stdin = child.stdin.take().context("open Minecraft console input")?;
    let mut stdout = capture(
        child
            .stdout
            .take()
            .context("open Minecraft console output")?,
        Arc::clone(&output),
        ui.clone(),
    );
    let mut stderr = capture(
        child.stderr.take().context("open Minecraft error output")?,
        Arc::clone(&output),
        ui.clone(),
    );
    let status = loop {
        tokio::select! {
            status = child.wait() => break status.context("wait for Minecraft server"),
            command = input.recv() => {
                let Some(command) = command else { break child.wait().await.context("wait for Minecraft server") };
                let write = tokio::time::timeout(Duration::from_secs(2), stdin.write_all(format!("{command}\n").as_bytes())).await;
                if !matches!(write, Ok(Ok(()))) {
                    push_line(&output, b"Could not send command to the Minecraft server.");
                    ui.request_repaint();
                }
            }
        }
    };
    // Drain the final shutdown messages. A child process can inherit the pipes.
    if tokio::time::timeout(Duration::from_secs(1), async {
        let _ = tokio::join!(&mut stdout, &mut stderr);
    })
    .await
    .is_err()
    {
        stdout.abort();
        stderr.abort();
    }
    let status = status?;
    ensure!(
        status.success(),
        "Minecraft server exited with {status}. See the console output"
    );
    Ok(())
}

fn capture(
    mut source: impl AsyncRead + Unpin + Send + 'static,
    output: Arc<Mutex<VecDeque<String>>>,
    ui: egui::Context,
) -> JoinHandle<()> {
    tokio::spawn(async move {
        let mut buffer = [0; LINE_BYTES];
        let mut line = Vec::new();
        while let Ok(size) = source.read(&mut buffer).await {
            if size == 0 {
                break;
            }
            for &byte in &buffer[..size] {
                if byte == b'\n' || line.len() == LINE_BYTES {
                    push_line(&output, &line);
                    line.clear();
                }
                if byte != b'\n' {
                    line.push(byte);
                }
            }
            ui.request_repaint();
        }
        if !line.is_empty() {
            push_line(&output, &line);
            ui.request_repaint();
        }
    })
}

fn push_line(output: &Mutex<VecDeque<String>>, line: &[u8]) {
    let mut output = output.lock().unwrap_or_else(|error| error.into_inner());
    if output.len() == OUTPUT_LINES {
        output.pop_front();
    }
    let line = line.strip_suffix(b"\r").unwrap_or(line);
    output.push_back(String::from_utf8_lossy(line).into_owned());
}

pub async fn pick_folder() -> Option<PathBuf> {
    #[cfg(any(windows, target_os = "macos"))]
    {
        rfd::AsyncFileDialog::new()
            .set_title("Select Minecraft server folder")
            .pick_folder()
            .await
            .map(|folder| folder.path().to_path_buf())
    }
    #[cfg(not(any(windows, target_os = "macos")))]
    {
        let output = Command::new("zenity")
            .args([
                "--file-selection",
                "--directory",
                "--title=Select Minecraft server folder",
            ])
            .output()
            .await
            .ok()?;
        output
            .status
            .success()
            .then(|| PathBuf::from(String::from_utf8_lossy(&output.stdout).trim_end_matches('\n')))
    }
}

pub async fn pick_jar() -> Option<PathBuf> {
    #[cfg(any(windows, target_os = "macos"))]
    {
        rfd::AsyncFileDialog::new()
            .set_title("Select an existing Spigot server JAR")
            .add_filter("Server JAR", &["jar"])
            .pick_file()
            .await
            .map(|file| file.path().to_path_buf())
    }
    #[cfg(not(any(windows, target_os = "macos")))]
    {
        let result = Command::new("zenity")
            .args([
                "--file-selection",
                "--title=Select an existing Spigot server JAR",
                "--file-filter=Server JAR | *.jar",
            ])
            .output()
            .await
            .ok()?;
        result
            .status
            .success()
            .then(|| PathBuf::from(String::from_utf8_lossy(&result.stdout).trim_end_matches('\n')))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn java_uses_selected_directory_and_ram() -> Result<()> {
        let dir = tempfile::tempdir()?;
        assert!(java_command(dir.path(), 2048).await.is_err());
        std::fs::write(dir.path().join("server.jar"), [])?;
        assert!(java_command(dir.path(), 0).await.is_err());
        let cmd = java_command(dir.path(), 2048).await?;
        assert_eq!(cmd.as_std().get_current_dir(), Some(dir.path()));
        assert_eq!(
            cmd.as_std().get_args().collect::<Vec<_>>(),
            ["-Xmx2048M", "-jar", "server.jar", "nogui"]
        );
        Ok(())
    }

    #[tokio::test]
    async fn console_captures_long_lines_and_final_partial_line() {
        let output = Arc::new(Mutex::new(VecDeque::new()));
        let mut bytes = vec![b'a'; LINE_BYTES + 1];
        bytes.extend_from_slice(b"\r\nlast");
        capture(
            std::io::Cursor::new(bytes),
            Arc::clone(&output),
            egui::Context::default(),
        )
        .await
        .unwrap();
        let lines = output.lock().unwrap();
        assert_eq!(lines[0].len(), LINE_BYTES);
        assert_eq!(lines[1], "a");
        assert_eq!(lines[2], "last");
    }

    #[tokio::test]
    #[ignore = "requires a JDK to build the miniature server JAR"]
    async fn drives_a_java_server_jar_through_the_console() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let source = r#"
import java.io.*;
public class Server {
    public static void main(String[] args) throws Exception {
        if (args.length != 1 || !args[0].equals("nogui")) System.exit(2);
        System.out.println(java.lang.management.ManagementFactory.getRuntimeMXBean().getInputArguments().get(0));
        System.err.println("server stderr");
        BufferedReader input = new BufferedReader(new InputStreamReader(System.in));
        System.out.println("command: " + input.readLine());
        if (!"stop".equals(input.readLine())) System.exit(3);
        System.out.println("Server stopped");
    }
}
"#;
        std::fs::write(dir.path().join("Server.java"), source)?;
        let java = java().await;
        for args in [
            ["-m", "jdk.compiler/com.sun.tools.javac.Main", "Server.java"].as_slice(),
            [
                "-m",
                "jdk.jartool/sun.tools.jar.Main",
                "--create",
                "--file",
                "server.jar",
                "--main-class",
                "Server",
                "Server.class",
            ]
            .as_slice(),
        ] {
            let result = Command::new(&java)
                .current_dir(dir.path())
                .args(args)
                .output()
                .await?;
            ensure!(
                result.status.success(),
                "build test server.jar: {}",
                String::from_utf8_lossy(&result.stderr)
            );
        }
        let (commands, input) = mpsc::channel(2);
        commands.send("list".into()).await?;
        commands.send("stop".into()).await?;
        let console = Arc::<Mutex<VecDeque<String>>>::default();
        let command = java_command(dir.path(), 512).await?;
        tokio::time::timeout(
            Duration::from_secs(15),
            run(
                command,
                input,
                Arc::clone(&console),
                egui::Context::default(),
            ),
        )
        .await??;
        let output = console.lock().unwrap();
        for line in [
            "-Xmx512M",
            "server stderr",
            "command: list",
            "Server stopped",
        ] {
            assert!(
                output.iter().any(|seen| seen == line),
                "missing {line}: {output:?}"
            );
        }
        Ok(())
    }
}
