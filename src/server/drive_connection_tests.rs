//! Opt-in end-to-end checks: authenticated FreeRDP -> RDPDR -> real FUSE -> files.
//! No compositor, physical display, user session hooks, or user files are used.

use super::*;
use crate::drives::DriveMode;
use ironrdp_server::{
    DesktopSize, DisplayContext, RdpServerDisplay, RdpServerDisplayUpdates, ServerEvent,
    ServerResult,
};
use std::fs::{self, DirBuilder, File, OpenOptions};
use std::io::{BufRead, BufReader, Read, Seek, SeekFrom, Write};
use std::os::fd::IntoRawFd;
use std::os::unix::ffi::OsStrExt;
use std::os::unix::fs::{DirBuilderExt, FileExt, MetadataExt, PermissionsExt};
use std::path::PathBuf;
use std::process::{Child, Command, Stdio};
use std::sync::atomic::{AtomicU64, Ordering};
use tokio::task::JoinHandle;

const USER: &str = "drive-test-user";
const PASSWORD: &str = "loopback-drive-test-password";
const DEADLINE: Duration = Duration::from_secs(40);
static NEXT_DIRECTORY: AtomicU64 = AtomicU64::new(1);

struct IdleDisplay;
#[async_trait::async_trait]
impl RdpServerDisplay for IdleDisplay {
    async fn size(&mut self) -> DesktopSize {
        DesktopSize {
            width: 800,
            height: 600,
        }
    }
    async fn updates(
        &mut self,
        _: DisplayContext,
    ) -> ServerResult<Box<dyn RdpServerDisplayUpdates>> {
        Ok(Box::new(Self))
    }
}
#[async_trait::async_trait]
impl RdpServerDisplayUpdates for IdleDisplay {
    async fn next_update(&mut self) -> ServerResult<Option<ironrdp_server::DisplayUpdate>> {
        std::future::pending().await
    }
}

struct TestDirectory(PathBuf);
impl TestDirectory {
    fn new() -> Self {
        Self::new_in(&std::env::temp_dir())
    }

    fn client() -> Self {
        let base = std::env::var_os("HYPR_RDP_TEST_CLIENT_DIR")
            .map(PathBuf::from)
            .unwrap_or_else(std::env::temp_dir);
        Self::new_in(&base)
    }

    fn new_in(base: &Path) -> Self {
        let path = base.join(format!(
            "hypr-rdp-drive-e2e-{}-{}",
            std::process::id(),
            NEXT_DIRECTORY.fetch_add(1, Ordering::Relaxed)
        ));
        DirBuilder::new().mode(0o700).create(&path).unwrap();
        Self(path)
    }
}
impl Drop for TestDirectory {
    fn drop(&mut self) {
        // Never recurse through a mount if a failed test has not torn it down.
        if fs::read_to_string("/proc/self/mountinfo")
            .is_ok_and(|info| !info.contains(self.0.to_str().unwrap()))
        {
            let _ = fs::remove_dir_all(&self.0);
        }
    }
}

// close(2) can wait for an asynchronous FUSE reply, even while unwinding.
// Keep the executor free to deliver that reply on both success and failure.
struct RetainedFile(Option<File>);
impl std::ops::Deref for RetainedFile {
    type Target = File;
    fn deref(&self) -> &File {
        self.0.as_ref().unwrap()
    }
}
impl Drop for RetainedFile {
    fn drop(&mut self) {
        if let Some(file) = self.0.take() {
            std::thread::spawn(move || drop(file));
        }
    }
}

fn check_sync(file: &File) {
    if let Err(error) = file.sync_all() {
        // FreeRDP versions without FlushBuffers must expose this exact error,
        // not an invented durability acknowledgment. A capable client may succeed.
        assert_eq!(error.raw_os_error(), Some(libc::EOPNOTSUPP));
        eprintln!("Client does not support FlushBuffers; unsupported durability was propagated");
    }
}

struct Process(Child);
impl Process {
    fn stop(&mut self) {
        let _ = self.0.kill();
        let _ = self.0.wait();
    }
}
impl Drop for Process {
    fn drop(&mut self) {
        self.stop();
    }
}

struct Client {
    process: Process,
    _display: Process,
    log: PathBuf,
}
impl Client {
    async fn start(addr: SocketAddr, export: &Path, work: &Path) -> Self {
        let export = export.to_path_buf();
        let work = work.to_path_buf();
        // exec closes inherited CLOEXEC FUSE descriptors and may wait for a
        // flush reply. Keep the RDP executor available while spawning clients.
        tokio::task::spawn_blocking(move || Self::launch(addr, &export, &work))
            .await
            .unwrap()
    }

    fn launch(addr: SocketAddr, export: &Path, work: &Path) -> Self {
        let mut display = Process(
            Command::new("Xvfb")
                .args([
                    "-displayfd",
                    "1",
                    "-screen",
                    "0",
                    "1024x768x24",
                    "-nolisten",
                    "tcp",
                ])
                .stdout(Stdio::piped())
                .stderr(Stdio::null())
                .spawn()
                .expect("Xvfb is required"),
        );
        let mut number = String::new();
        BufReader::new(display.0.stdout.take().unwrap())
            .read_line(&mut number)
            .unwrap();
        assert!(!number.trim().is_empty(), "Xvfb did not allocate a display");
        let log = work.join("freerdp.log");
        let stderr = File::create(&log).unwrap();
        let mut process = Process(
            Command::new("xfreerdp3")
                .args([
                    format!("/v:{addr}"),
                    format!("/u:{USER}"),
                    "/from-stdin:force".into(),
                    "/sec:nla".into(),
                    "/auth-pkg-list:none,ntlm".into(),
                    "/cert:ignore".into(),
                    "/size:800x600".into(),
                    "-clipboard".into(),
                    format!("/drive:SMOKE,{}", export.display()),
                    "/sound:sys:alsa,dev:null".into(),
                ])
                .env("DISPLAY", format!(":{}", number.trim()))
                .stdin(Stdio::piped())
                .stdout(Stdio::from(stderr.try_clone().unwrap()))
                .stderr(Stdio::from(stderr))
                .spawn()
                .expect("xfreerdp3 is required"),
        );
        writeln!(process.0.stdin.take().unwrap(), "{PASSWORD}").unwrap();
        Self {
            process,
            _display: display,
            log,
        }
    }
}

struct TestServer {
    task: JoinHandle<ServerResult<()>>,
    events: tokio::sync::mpsc::UnboundedSender<ServerEvent>,
    addr: SocketAddr,
}
impl TestServer {
    async fn start(mode: DriveMode, root: PathBuf) -> Self {
        if let Ok(filter) = tracing_subscriber::EnvFilter::try_from_default_env() {
            let _ = tracing_subscriber::fmt()
                .with_env_filter(filter)
                .with_test_writer()
                .try_init();
        }
        let _ = rustls::crypto::aws_lc_rs::default_provider().install_default();
        let key = rcgen::KeyPair::generate().unwrap();
        let cert = rcgen::CertificateParams::new(vec!["localhost".into()])
            .unwrap()
            .self_signed(&key)
            .unwrap();
        let config = rustls::ServerConfig::builder_with_provider(Arc::new(
            rustls::crypto::aws_lc_rs::default_provider(),
        ))
        .with_safe_default_protocol_versions()
        .unwrap()
        .with_no_client_auth()
        .with_single_cert(
            vec![cert.der().clone()],
            rustls::pki_types::PrivatePkcs8KeyDer::from(key.serialize_der()).into(),
        )
        .unwrap();
        let authentication =
            PreparedAuthentication::new(crate::config::AuthConfig::Configured(ConfigCredentials {
                username: USER.into(),
                domain: None,
                password: PASSWORD.into(),
            }))
            .unwrap();
        let mut server = RdpServer::builder()
            .with_addr(([127, 0, 0, 1], 0))
            .with_hybrid(
                tokio_rustls::TlsAcceptor::from(Arc::new(config)),
                key.public_key_raw().to_vec(),
            )
            .with_no_input()
            .with_display_handler(IdleDisplay)
            .with_credential_validator(authentication.validator)
            .with_connection_policy(authentication.security.connection_policy())
            .with_sound_factory(crate::drives::compatibility_sound_factory(mode))
            .with_rdpdr_factory(crate::drives::factory(mode, Some(root)).unwrap())
            .build();
        server.set_credentials(authentication.credentials);
        let events = server.event_sender().clone();
        let task = tokio::task::spawn_local(async move { server.run().await });
        let (tx, rx) = tokio::sync::oneshot::channel();
        events.send(ServerEvent::GetLocalAddr(tx)).unwrap();
        let addr = tokio::time::timeout(DEADLINE, rx)
            .await
            .unwrap()
            .unwrap()
            .unwrap();
        Self { task, events, addr }
    }
    async fn stop(&mut self) {
        self.events
            .send(ServerEvent::Quit("drive integration check complete".into()))
            .unwrap();
        tokio::time::timeout(DEADLINE, &mut self.task)
            .await
            .unwrap()
            .unwrap()
            .unwrap();
    }
}
impl Drop for TestServer {
    fn drop(&mut self) {
        self.task.abort();
    }
}

async fn mounted(root: &Path, client: &mut Client) -> PathBuf {
    tokio::time::timeout(DEADLINE, async {
        loop {
            if let Some(status) = client.process.0.try_wait().unwrap() {
                panic!(
                    "FreeRDP exited {status}: {}",
                    fs::read_to_string(&client.log).unwrap()
                );
            }
            let root = root.to_path_buf();
            let found = tokio::task::spawn_blocking(move || {
                for session in fs::read_dir(root).into_iter().flatten().flatten() {
                    if !session.file_type().ok()?.is_dir() {
                        continue;
                    }
                    for disk in fs::read_dir(session.path()).into_iter().flatten().flatten() {
                        if disk.file_name().as_encoded_bytes().first() == Some(&b'.') {
                            continue;
                        }
                        if disk.path().join("seed.txt").is_file() {
                            return Some(disk.path());
                        }
                    }
                }
                None
            })
            .await
            .unwrap();
            if let Some(path) = found {
                return path;
            }
            tokio::time::sleep(Duration::from_millis(25)).await;
        }
    })
    .await
    .unwrap_or_else(|_| {
        panic!(
            "redirected disk did not mount: {}",
            fs::read_to_string(&client.log).unwrap()
        )
    })
}

async fn unmounted(root: &Path) {
    tokio::time::timeout(DEADLINE, async {
        loop {
            if !fs::read_to_string("/proc/self/mountinfo")
                .unwrap()
                .contains(root.to_str().unwrap())
            {
                return;
            }
            tokio::time::sleep(Duration::from_millis(25)).await;
        }
    })
    .await
    .expect("owned FUSE mounts remained after disconnect");
}

fn volume_bytes(path: &Path) -> u64 {
    let path = std::ffi::CString::new(path.as_os_str().as_bytes()).unwrap();
    let mut info = std::mem::MaybeUninit::<libc::statvfs>::uninit();
    // SAFETY: path is a NUL-terminated string; statvfs initializes info on success.
    assert_eq!(
        unsafe { libc::statvfs(path.as_ptr(), info.as_mut_ptr()) },
        0
    );
    // SAFETY: the successful call above initialized the complete structure.
    let info = unsafe { info.assume_init() };
    info.f_blocks * info.f_frsize
}

#[tokio::test(flavor = "current_thread")]
#[ignore = "requires /dev/fuse, fusermount3, Xvfb, xfreerdp3; run as an unprivileged user"]
async fn real_drive_redirect_read_write_and_reconnect() {
    tokio::task::LocalSet::new()
        .run_until(async {
            let temporary = TestDirectory::new();
            let client_directory = TestDirectory::client();
            let export = client_directory.0.join("export");
            let second = client_directory.0.join("second");
            fs::create_dir(&export).unwrap();
            fs::create_dir(&second).unwrap();
            fs::write(export.join("seed.txt"), b"first-client").unwrap();
            fs::write(second.join("seed.txt"), b"second-client").unwrap();
            fs::write(export.join("case.txt"), b"lower-case-client-file").unwrap();
            fs::write(export.join("CASE.TXT"), b"upper-case-client-file").unwrap();
            fs::write(
                export.join("hardlink-a.txt"),
                b"hardlink-content-must-survive",
            )
            .unwrap();
            fs::hard_link(export.join("hardlink-a.txt"), export.join("hardlink-b.txt")).unwrap();
            // Many entries detect incomplete enumeration; names exercise UTF-16.
            for index in 0..96 {
                fs::write(
                    export.join(format!("файл-{index:03}.txt")),
                    index.to_string(),
                )
                .unwrap();
            }
            let root = temporary.0.join("mounts");
            let mut server = TestServer::start(DriveMode::ReadWrite, root.clone()).await;
            let mut client = Client::start(server.addr, &export, &temporary.0).await;
            let disk = mounted(&root, &mut client).await;
            let old_path = disk.join("seed.txt");
            let old = Arc::new(RetainedFile(Some(
                tokio::task::spawn_blocking(move || File::open(old_path).unwrap())
                    .await
                    .unwrap(),
            )));
            let exported = export.clone();
            let local_copy = temporary.0.join("copied-out.bin");
            let local_input = temporary.0.join("copy-in.bin");
            tokio::task::spawn_blocking(move || {
                let mut names = fs::read_dir(&disk)
                    .unwrap()
                    .map(|entry| entry.unwrap().file_name())
                    .collect::<Vec<_>>();
                names.sort();
                assert_eq!(names.len(), 101);
                for index in 0..96 {
                    assert!(names.contains(&format!("файл-{index:03}.txt").into()));
                }
                assert_eq!(
                    fs::read(disk.join("case.txt")).unwrap(),
                    b"lower-case-client-file"
                );
                assert_eq!(
                    fs::read(disk.join("CASE.TXT")).unwrap(),
                    b"upper-case-client-file"
                );
                assert_ne!(
                    fs::metadata(disk.join("case.txt")).unwrap().ino(),
                    fs::metadata(disk.join("CASE.TXT")).unwrap().ino()
                );
                let linked = disk.join("hardlink-b.txt");
                assert_eq!(fs::metadata(&linked).unwrap().nlink(), 2);
                assert_eq!(
                    OpenOptions::new()
                        .write(true)
                        .truncate(true)
                        .open(&linked)
                        .unwrap_err()
                        .raw_os_error(),
                    Some(libc::EOPNOTSUPP)
                );
                let linked_handle = OpenOptions::new().write(true).open(&linked).unwrap();
                assert_eq!(
                    linked_handle.set_len(0).unwrap_err().raw_os_error(),
                    Some(libc::EOPNOTSUPP)
                );
                drop(linked_handle);
                assert_eq!(
                    fs::read(exported.join("hardlink-a.txt")).unwrap(),
                    b"hardlink-content-must-survive"
                );
                let directory = disk.join("Каталог с пробелами 😀");
                fs::create_dir(&directory).unwrap();
                assert!(fs::read_dir(&directory).unwrap().next().is_none());
                let file_path = directory.join("данные.bin");
                let mut file = OpenOptions::new()
                    .create_new(true)
                    .read(true)
                    .write(true)
                    .open(&file_path)
                    .unwrap();
                let data: Vec<u8> = (0..2 * 1024 * 1024 + 97)
                    .map(|index| ((index * 31 + 17) % 251) as u8)
                    .collect();
                fs::write(&local_input, &data).unwrap();
                fs::set_permissions(&local_input, fs::Permissions::from_mode(0o644)).unwrap();
                fs::copy(&local_input, disk.join("copied-in.bin")).unwrap();
                assert_eq!(fs::read(exported.join("copied-in.bin")).unwrap(), data);
                fs::remove_file(disk.join("copied-in.bin")).unwrap();
                file.write_all(&data).unwrap();
                check_sync(&file);
                file.seek(SeekFrom::Start(0)).unwrap();
                let mut actual = Vec::new();
                file.read_to_end(&mut actual).unwrap();
                assert_eq!(actual, data);
                fs::copy(&file_path, &local_copy).unwrap();
                assert_eq!(fs::read(&local_copy).unwrap(), data);
                assert_eq!(
                    fs::read(exported.join("Каталог с пробелами 😀/данные.bin")).unwrap(),
                    data
                );
                assert_eq!(volume_bytes(&disk), volume_bytes(&exported));
                let modified = std::time::UNIX_EPOCH + Duration::from_secs(1_650_000_123);
                file.set_modified(modified).unwrap();
                let remote_modified =
                    fs::metadata(exported.join("Каталог с пробелами 😀/данные.bin"))
                        .unwrap()
                        .modified()
                        .unwrap();
                assert!(
                    remote_modified
                        .duration_since(modified)
                        .unwrap_or_else(|error| error.duration())
                        < Duration::from_secs(2)
                );
                let mode = fs::metadata(&file_path).unwrap().permissions().mode();
                fs::set_permissions(&file_path, fs::Permissions::from_mode(mode & !0o200)).unwrap();
                assert!(fs::metadata(&file_path).unwrap().permissions().readonly());
                assert!(OpenOptions::new().write(true).open(&file_path).is_err());
                fs::set_permissions(&file_path, fs::Permissions::from_mode(mode | 0o200)).unwrap();
                assert!(!fs::metadata(&file_path).unwrap().permissions().readonly());
                file.set_len(13).unwrap();
                assert_eq!(file.metadata().unwrap().len(), 13);
                let large_offset = 5 * 1024 * 1024 * 1024 + 11;
                file.seek(SeekFrom::Start(large_offset)).unwrap();
                file.write_all(b"large-offset").unwrap();
                check_sync(&file);
                let mut end = [0; 12];
                assert_eq!(file.read_at(&mut end, large_offset).unwrap(), 12);
                assert_eq!(&end, b"large-offset");
                assert_eq!(file.metadata().unwrap().len(), large_offset + 12);
                file.set_len(13).unwrap();
                drop(file);
                let renamed = directory.join("переименовано.txt");
                fs::rename(&file_path, &renamed).unwrap();
                assert_eq!(fs::read(&renamed).unwrap(), &data[..13]);
                assert!(fs::remove_dir(&directory).is_err());
                fs::remove_file(&renamed).unwrap();
                fs::remove_dir(&directory).unwrap();
                assert!(!exported.join("Каталог с пробелами 😀").exists());
                let append_path = disk.join("append.txt");
                fs::write(&append_path, b"").unwrap();
                let mut through_mount = OpenOptions::new().append(true).open(&append_path).unwrap();
                let mut through_client = OpenOptions::new()
                    .append(true)
                    .open(exported.join("append.txt"))
                    .unwrap();
                let client_writer = std::thread::spawn(move || {
                    for index in 0..128 {
                        let record = format!("client-{index:04}\n");
                        assert_eq!(through_client.write(record.as_bytes()).unwrap(), record.len());
                        std::thread::yield_now();
                    }
                });
                let mut server_records = 0;
                for index in 0..128 {
                    let record = format!("server-{index:04}\n");
                    match through_mount.write(record.as_bytes()) {
                        Ok(written) => {
                            assert_eq!(written, record.len());
                            server_records += 1;
                        }
                        Err(error) => {
                            assert!(
                                matches!(error.raw_os_error(), Some(libc::EINVAL | libc::EOPNOTSUPP | libc::EIO)),
                                "unexpected append failure: {error}"
                            );
                            eprintln!("Client rejected the RDPDR append marker: {error}; verifying existing data was not overwritten");
                            break;
                        }
                    }
                }
                client_writer.join().unwrap();
                check_sync(&through_mount);
                drop(through_mount);
                let text = fs::read_to_string(exported.join("append.txt")).unwrap();
                let mut records: Vec<_> = text.lines().map(str::to_owned).collect();
                records.sort();
                let mut expected = Vec::new();
                for index in 0..128 {
                    expected.push(format!("client-{index:04}"));
                }
                for index in 0..server_records {
                    expected.push(format!("server-{index:04}"));
                }
                expected.sort();
                assert_eq!(
                    records, expected,
                    "append must not overwrite client-side writes"
                );
                fs::remove_file(append_path).unwrap();
            })
            .await
            .unwrap();
            client.process.stop();
            let old_check = Arc::clone(&old);
            tokio::time::timeout(
                DEADLINE,
                tokio::task::spawn_blocking(move || {
                    assert!(
                        old_check.read_at(&mut [0; 1], 0).is_err(),
                        "disconnected handle must not return cached or new-client data"
                    );
                }),
            )
            .await
            .unwrap()
            .unwrap();
            let mut next = Client::start(server.addr, &second, &temporary.0).await;
            let next_disk = mounted(&root, &mut next).await;
            let old_check = Arc::clone(&old);
            tokio::task::spawn_blocking(move || {
                assert_eq!(
                    fs::read(next_disk.join("seed.txt")).unwrap(),
                    b"second-client"
                );
                assert!(old_check.read_at(&mut [0; 1], 0).is_err());
            })
            .await
            .unwrap();
            drop(old);
            next.process.stop();
            unmounted(&root).await;
            server.stop().await;
        })
        .await;
}

#[tokio::test(flavor = "current_thread")]
#[ignore = "requires /dev/fuse, fusermount3, Xvfb, xfreerdp3; run as an unprivileged user"]
async fn real_drive_redirect_read_only_rejects_mutations() {
    tokio::task::LocalSet::new()
        .run_until(async {
            let temporary = TestDirectory::new();
            let client_directory = TestDirectory::client();
            let export = client_directory.0.join("export");
            fs::create_dir(&export).unwrap();
            fs::write(export.join("seed.txt"), b"must-not-change").unwrap();
            let root = temporary.0.join("mounts");
            let mut server = TestServer::start(DriveMode::ReadOnly, root.clone()).await;
            let mut client = Client::start(server.addr, &export, &temporary.0).await;
            let disk = mounted(&root, &mut client).await;
            let exported = export.clone();
            tokio::task::spawn_blocking(move || {
                assert_eq!(fs::read(disk.join("seed.txt")).unwrap(), b"must-not-change");
                let descriptor = File::open(disk.join("seed.txt")).unwrap().into_raw_fd();
                // SAFETY: this descriptor was transferred out of File and is closed exactly once.
                assert_eq!(
                    unsafe { libc::close(descriptor) },
                    0,
                    "ordinary read-only close must not fail durability checks"
                );
                assert!(fs::write(disk.join("seed.txt"), b"overwrite").is_err());
                assert!(fs::write(disk.join("new.txt"), b"create").is_err());
                assert!(fs::create_dir(disk.join("new-dir")).is_err());
                assert!(fs::rename(disk.join("seed.txt"), disk.join("renamed.txt")).is_err());
                assert!(fs::remove_file(disk.join("seed.txt")).is_err());
                assert_eq!(
                    fs::read(exported.join("seed.txt")).unwrap(),
                    b"must-not-change"
                );
                assert_eq!(fs::read_dir(exported).unwrap().count(), 1);
            })
            .await
            .unwrap();
            client.process.stop();
            unmounted(&root).await;
            server.stop().await;
        })
        .await;
}
