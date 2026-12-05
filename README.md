# LanBridge

LanBridge creates an eight-player virtual LAN for Windows and macOS. Create a room, share its six-character code, and play over the private `10.88.0.0/24` network. The host uses `10.88.0.1`. Guests receive `10.88.0.2` through `10.88.0.8`.

## Build and play

Install current stable Rust. On Windows, install Visual Studio Build Tools with **Desktop development with C++** and build from an environment with the MSVC linker. On macOS, install the Command Line Tools with `xcode-select --install` and run these commands from a native Intel or Apple Silicon terminal.

```sh
cargo build --locked --release -p lanbridge
cargo test --locked --workspace
```

Launch `target/release/lanbridge.exe` on Windows or `target/release/lanbridge` on macOS. The Windows executable includes Wintun. Select **Relaunch as administrator** if prompted. On macOS, approve the administrator prompt when connecting. The macOS helper runs the utun adapter with elevated privileges while the GUI and updater run as your user. Use a writable installation directory so **Install & Restart** can replace the executable. The macOS packages use ad hoc signing.

In **Settings**, enter your nickname, relay address such as `relay.example.net:41888`, and the relay's public key. Every player uses the same address and public key. Click **Create Room** or enter a friend's code and click **Connect**.

The discovery forwarder handles Minecraft Java's `224.0.2.60:4445` and selected UDP game ports on `10.88.0.255` and `255.255.255.255`. Games that bind discovery to a physical interface or require Ethernet discovery may need **Direct Connect** using the host's virtual IP and game port. Allow the game to receive traffic on the virtual adapter in the host firewall. The standalone relay requires outbound UDP. The Cloudflare Workers relay can carry fallback traffic over secure WebSockets.

## Run a Minecraft server

Open **Server Management** and select a folder. If it has no `server.jar`, choose **Vanilla**, **Paper**, or **Spigot**, then choose a version. Vanilla downloads from [Mojang's Java version manifest](https://piston-meta.mojang.com/mc/game/version_manifest_v2.json). Paper downloads the latest stable build of the selected version from [PaperMC](https://docs.papermc.io/misc/downloads-service/). Spigot lists revisions from the [SpigotMC index](https://hub.spigotmc.org/versions/) and builds the JAR locally through [BuildTools](https://www.spigotmc.org/wiki/buildtools/). Spigot needs Git and a version-compatible JDK.

Set the maximum Java heap in MiB and click **Start Server**. Install the Java version required by your server. LanBridge runs the JAR from the selected folder so the server uses that folder's world and settings.

The console shows server output and errors. Type a Minecraft console command such as `list` and press **Enter** or click **Send**. Switch back to **Game Lobby** without interrupting the server. Use **Stop Server** to save the world and shut down before closing or updating LanBridge.

On an Intel Mac, open the release's `.dmg` and drag **LanBridge.app** into Applications. Put it in a writable folder if macOS requires administrator access to update it in Applications. Older standalone installs can use the same disk image to switch to the Finder app.

## Deploy the Cloudflare Workers relay

The Workers relay keeps rooms in a Durable Object and forwards encrypted game packets over secure WebSockets. Direct connections still use UDP. LanBridge tries Cloudflare STUN to discover the public UDP endpoint and can use the WebSocket relay when UDP is unavailable. Use a LanBridge build that supports WebSocket relays.

With stable Rust and Cloudflare Wrangler installed, run the key generator from the repository root:

```sh
cargo run --locked -p lanbridge-relay -- --generate-key
rustup target add wasm32-unknown-unknown
cargo install --locked worker-build --version 0.9.0
cd crates/cloudflare-worker
wrangler login
wrangler deploy
wrangler secret put LANBRIDGE_RELAY_SECRET
```

Enter the generated **private key** at the Wrangler secret prompt. In LanBridge **Settings**, enter `wss://<your-worker-hostname>/relay` and the matching **public key**. Use the hostname printed by Wrangler. For local testing, put the private key in an untracked `.dev.vars` file in `crates/cloudflare-worker`, run `wrangler dev`, and set the app relay address to `ws://127.0.0.1:8787/relay`.

Cloudflare [Durable Objects limits and pricing](https://developers.cloudflare.com/durable-objects/platform/pricing/) apply. Active rooms send regular heartbeat messages, and room membership is cleared when the Worker is redeployed.

## Run the standalone UDP relay

On an Oracle Cloud Always Free eligible Linux VM with a public IPv4 address, allow inbound **UDP 41888** in both the cloud security list or NSG and the VM firewall. Oracle's Always Free shape availability varies by account and region. Any Linux VPS with public UDP access works.

Clone this repository on the VM, install stable Rust and the distribution's C linker, then run:

```sh
cargo build --locked --release -p lanbridge-relay
./target/release/lanbridge-relay --generate-key
read -rs -p "Relay private key: " LANBRIDGE_RELAY_SECRET
printf '\n'
export LANBRIDGE_RELAY_SECRET
./target/release/lanbridge-relay
```

Share the **public key** and `public-ip:41888` with players. Keep the private key on the server. Persist it in a restricted service environment file to keep the public key stable across reboots. Optional `LANBRIDGE_BIND` overrides `0.0.0.0:41888`. Rooms are kept in memory and expire when disconnected players time out. The relay learns room membership and network endpoints. Game packets are encrypted separately between peers using X25519-derived directional XChaCha20-Poly1305 keys. Use a relay and room members you trust.

## Ship an over-the-air update

GitHub Actions builds Windows x86-64 and Intel macOS on branch pushes, pull requests, and manual runs. A stable tag publishes the Windows ZIP, the Intel Mac disk image, and the Intel Mac archive used by the built-in updater.

1. Set `[workspace.package].version` in `Cargo.toml`, run `cargo check --workspace` to refresh `Cargo.lock`, and commit both.
2. Push the commit and a matching tag. For example, for version `0.1.1`:

   ```sh
   git push
   git tag v0.1.1
   git push origin v0.1.1
   ```

3. GitHub Actions publishes the Windows and Intel Mac archives after testing. Installed builds check the configured public GitHub repository at launch and through **Check for updates**. When friends select **Install & Restart**, LanBridge validates the archive size and GitHub's SHA-256 digest before replacing the executable.

The default updater repository is `RishabhSihag754/NetMC`. GitHub Actions sets the compile-time `LANBRIDGE_GITHUB_OWNER` and `LANBRIDGE_GITHUB_REPO` to the repository running the workflow. Set those variables when building locally for a different release repository. To make builds ready to connect to your relay, set the optional GitHub Actions repository variables `LANBRIDGE_DEFAULT_RELAY` and `LANBRIDGE_DEFAULT_RELAY_KEY`. Players can override them in Settings.
