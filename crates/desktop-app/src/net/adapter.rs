use super::platform;
use anyhow::{Context, Result};
use lanbridge_shared::{virtual_ip, MTU, PREFIX};
use std::sync::Arc;
use tokio::{sync::mpsc, task::JoinHandle};

type Packet = Vec<u8>;

pub struct Adapter {
    inbound: mpsc::Receiver<Packet>,
    outbound: mpsc::Sender<Packet>,
    tasks: Vec<JoinHandle<Result<()>>>,
    pub label: String,
}

impl Drop for Adapter {
    fn drop(&mut self) {
        for task in &self.tasks {
            task.abort();
        }
    }
}

impl Adapter {
    pub async fn start(slot: u8, events: &super::Events) -> Result<Self> {
        #[cfg(target_os = "macos")]
        if !platform::elevated() {
            return mac::start(slot, events).await;
        }
        #[cfg(not(target_os = "macos"))]
        let _ = events;
        let (device, label) = create(slot).await?;
        let (input, inbound) = mpsc::channel(128);
        let (outbound, mut output) = mpsc::channel::<Packet>(128);
        let device = Arc::new(device);
        let reader = Arc::clone(&device);

        // Separate read/write tasks keep a slow OS receive queue from blocking
        // UDP heartbeat work. The bounded queue limits memory during bursts.
        let read = tokio::spawn(async move {
            let mut bytes = [0; MTU];
            loop {
                let size = reader.recv(&mut bytes).await.context("read TUN adapter")?;
                if size != 0 && input.send(bytes[..size].to_vec()).await.is_err() {
                    return Ok(());
                }
            }
        });
        let write = tokio::spawn(async move {
            while let Some(packet) = output.recv().await {
                let size = device
                    .send(&packet)
                    .await
                    .context("inject packet into TUN adapter")?;
                anyhow::ensure!(size == packet.len(), "short TUN write");
            }
            Ok(())
        });
        Ok(Self {
            inbound,
            outbound,
            tasks: vec![read, write],
            label,
        })
    }

    pub async fn recv(&mut self) -> Result<Packet> {
        let result = self.inbound.recv().await.context("TUN reader stopped")?;
        anyhow::ensure!(!self.outbound.is_closed(), "TUN writer stopped");
        Ok(result)
    }

    pub fn writer(&self) -> mpsc::Sender<Packet> {
        self.outbound.clone()
    }
}

async fn create(slot: u8) -> Result<(tun_rs::AsyncDevice, String)> {
    let builder = tun_rs::DeviceBuilder::new()
        .ipv4(virtual_ip(slot), PREFIX, None)
        .mtu(MTU as u16);

    #[cfg(windows)]
    let builder = builder.name("LanBridge").metric(5);
    #[cfg(target_os = "macos")]
    let builder = builder.packet_information(false).associate_route(false);

    let device = builder
        .build_async()
        .context("create and configure TUN interface")?;
    let name = device.name().context("read TUN interface name")?;
    #[cfg(target_os = "macos")]
    let routes = platform::configure_subnet(&name, slot).await?;
    #[cfg(not(target_os = "macos"))]
    let routes = "route 10.88.0.0/24";
    let label = match platform::configure(&device).await {
        Ok(()) => format!("{name} ready · {routes} · MTU {MTU}"),
        Err(error) => format!("{name} ready · {routes} · {error:#}"),
    };
    Ok((device, label))
}

#[cfg(target_os = "macos")]
pub use mac::run_helper;

#[cfg(target_os = "macos")]
mod mac {
    use super::*;
    use anyhow::bail;
    use std::{path::Path, time::Duration};
    use tokio::{
        io::{AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt},
        net::{UnixListener, UnixStream},
        process::Command,
    };
    const ADAPTER_TIMEOUT: Duration = Duration::from_secs(35);

    const APPLESCRIPT: &str = r#"
on run argv
  set launchCommand to quoted form of (item 1 of argv) & " --tun-helper " & quoted form of (item 2 of argv) & " " & quoted form of (item 3 of argv) & " " & quoted form of (item 4 of argv)
  do shell script launchCommand with administrator privileges
end run
"#;

    pub async fn start(slot: u8, events: &super::super::Events) -> Result<Adapter> {
        // macOS has a short sun_path limit. A private directory in /tmp keeps
        // the filename short and blocks other unprivileged users.
        let directory = tempfile::Builder::new().prefix("lb-").tempdir_in("/tmp")?;
        let path = directory.path().join("tun");
        let listener = UnixListener::bind(&path).context("bind private macOS TUN helper socket")?;
        let executable = std::env::current_exe().context("locate LanBridge executable")?;
        // SAFETY: getuid has no arguments or memory side effects.
        let uid = unsafe { libc::getuid() }.to_string();
        let child = Command::new("/usr/bin/osascript")
            .args(["-e", APPLESCRIPT, "--"])
            .arg(executable)
            .arg(&path)
            .arg(slot.to_string())
            .arg(uid)
            .stderr(std::process::Stdio::piped())
            .kill_on_drop(true)
            .spawn()
            .context("show macOS administrator prompt")?;
        let mut wait = Box::pin(child.wait_with_output());
        events.log("Waiting for macOS administrator approval. Check for the system prompt.");

        let mut stream = tokio::time::timeout(Duration::from_secs(90), async {
            loop {
                tokio::select! {
                    result = &mut wait => {
                        let output = result.context("wait for macOS administrator prompt")?;
                        bail!("macOS TUN helper did not start: {}", String::from_utf8_lossy(&output.stderr).trim());
                    }
                    result = listener.accept() => {
                        let (stream, _) = result?;
                        if stream.peer_cred()?.uid() == 0 {
                            return Ok(stream);
                        }
                    }
                }
            }
        }).await.context("macOS administrator approval timed out. Retry and respond to the system prompt.")??;
        drop(listener);
        drop(directory);
        events.log("macOS approved the helper. Configuring the virtual adapter.");
        let response = tokio::time::timeout(ADAPTER_TIMEOUT, read_frame(&mut stream))
            .await
            .context("macOS approved the helper, but the virtual adapter did not finish starting")?
            .context("read macOS virtual adapter startup status")?;
        anyhow::ensure!(
            response.first() == Some(&1),
            "macOS TUN helper: {}",
            String::from_utf8_lossy(&response[1..])
        );
        let label = String::from_utf8_lossy(&response[1..]).into_owned();
        let (mut read_stream, mut write_stream) = stream.into_split();
        let (input, inbound) = mpsc::channel(128);
        let (outbound, mut output) = mpsc::channel::<Packet>(128);
        let read = tokio::spawn(async move {
            loop {
                let packet = read_frame(&mut read_stream).await?;
                if input.send(packet).await.is_err() {
                    return Ok(());
                }
            }
        });
        let write = tokio::spawn(async move {
            // Keep osascript alive until the IPC channel closes. Closing the
            // socket makes the privileged helper drop its utun device.
            let _child = wait;
            while let Some(packet) = output.recv().await {
                write_frame(&mut write_stream, &packet).await?;
            }
            Ok(())
        });
        Ok(Adapter {
            inbound,
            outbound,
            tasks: vec![read, write],
            label,
        })
    }

    pub async fn run_helper(path: &Path, slot: u8, user: u32) -> Result<()> {
        anyhow::ensure!(
            platform::elevated(),
            "TUN helper requires administrator approval"
        );
        anyhow::ensure!(
            (1..=lanbridge_shared::MAX_PLAYERS).contains(&slot),
            "invalid player slot"
        );
        let mut stream = UnixStream::connect(path)
            .await
            .context("connect to LanBridge GUI")?;
        anyhow::ensure!(
            stream.peer_cred()?.uid() == user && user != 0,
            "unexpected GUI user"
        );
        let result = tokio::select! {
            result = create(slot) => result,
            _ = stream.read_u8() => return Ok(()),
        };
        let (device, label) = match result {
            Ok(result) => result,
            Err(error) => {
                let reason = format!("{error:#}");
                let response = [b"\0".as_slice(), reason.as_bytes()].concat();
                write_frame(&mut stream, &response[..response.len().min(MTU)]).await?;
                return Err(error);
            }
        };
        let response = [b"\x01".as_slice(), label.as_bytes()].concat();
        write_frame(&mut stream, &response[..response.len().min(MTU)]).await?;
        let (mut read, mut write) = stream.into_split();
        tokio::select! {
            result = async {
                loop {
                    let packet = match read_frame(&mut read).await {
                        Ok(packet) => packet,
                        Err(err) if err.kind() == std::io::ErrorKind::UnexpectedEof => return Ok(()),
                        Err(err) => return Err(err.into()),
                    };
                    anyhow::ensure!(device.send(&packet).await? == packet.len(), "short utun write");
                }
            } => result,
            result = async {
                let mut bytes = [0; MTU];
                loop {
                    let len = device.recv(&mut bytes).await?;
                    if len > 0 {
                        write_frame(&mut write, &bytes[..len]).await?;
                    }
                }
            } => result,
        }
    }

    async fn read_frame(stream: &mut (impl AsyncRead + Unpin)) -> std::io::Result<Packet> {
        let length = usize::from(stream.read_u16().await?);
        if !(1..=MTU).contains(&length) {
            return Err(std::io::Error::new(
                std::io::ErrorKind::InvalidData,
                "invalid TUN frame length",
            ));
        }
        let mut bytes = vec![0; length];
        stream.read_exact(&mut bytes).await?;
        Ok(bytes)
    }

    async fn write_frame(
        stream: &mut (impl AsyncWrite + Unpin),
        packet: &[u8],
    ) -> std::io::Result<()> {
        stream.write_u16(packet.len() as u16).await?;
        stream.write_all(packet).await
    }

    #[cfg(test)]
    #[tokio::test]
    #[ignore = "requires macOS and a CI runner with administrator access"]
    async fn macos_helper_configures_real_utun() -> Result<()> {
        let app =
            std::env::var_os("LANBRIDGE_TEST_MAC_APP").context("set the desktop binary path")?;
        let directory = tempfile::Builder::new()
            .prefix("lb-test-")
            .tempdir_in("/tmp")?;
        let path = directory.path().join("tun");
        let listener = UnixListener::bind(&path)?;
        // SAFETY: getuid has no arguments or memory side effects.
        let uid = unsafe { libc::getuid() }.to_string();
        let child = Command::new("/usr/bin/sudo")
            .arg("-n")
            .arg(app)
            .arg("--tun-helper")
            .arg(&path)
            .arg("8")
            .arg(uid)
            .stderr(std::process::Stdio::piped())
            .kill_on_drop(true)
            .spawn()?;
        let mut child = Box::pin(child.wait_with_output());
        let mut stream = tokio::time::timeout(Duration::from_secs(10), async {
            tokio::select! {
                output = &mut child => bail!("helper exited: {}", String::from_utf8_lossy(&output?.stderr)),
                connection = listener.accept() => Ok(connection?.0),
            }
        }).await.context("waiting for the native utun helper connection")??;
        anyhow::ensure!(stream.peer_cred()?.uid() == 0, "unexpected helper user");
        let status = tokio::time::timeout(ADAPTER_TIMEOUT, read_frame(&mut stream))
            .await
            .context("waiting for the native utun helper status")??;
        anyhow::ensure!(
            status[0] == 1,
            "native utun setup: {}",
            String::from_utf8_lossy(&status[1..])
        );
        let label = String::from_utf8_lossy(&status[1..]);
        let name = label
            .split_whitespace()
            .next()
            .context("missing interface name")?;
        anyhow::ensure!(name.starts_with("utun"), "unexpected interface: {label}");
        for slot in 1..8 {
            let address = virtual_ip(slot).to_string();
            let route = platform::mac_route_interface(&address).await?;
            assert_eq!(route.as_deref(), Some(name), "route for {address}");
        }
        let other = platform::mac_route_interface("10.88.0.254").await?;
        if std::env::var_os("LANBRIDGE_TEST_CONFLICTING_ROUTE").is_some() {
            assert!(label.contains("existing subnet route preserved"), "{label}");
            assert_eq!(other.as_deref(), Some("lo0"), "preserved subnet route");
        } else {
            assert_eq!(other.as_deref(), Some(name), "subnet route");
        }
        drop(stream);
        let output = tokio::time::timeout(Duration::from_secs(10), &mut child).await??;
        anyhow::ensure!(
            output.status.success(),
            "helper shutdown: {}",
            String::from_utf8_lossy(&output.stderr)
        );
        Ok(())
    }
}
