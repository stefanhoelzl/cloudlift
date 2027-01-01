//! Real virtual machines from Amazon's published Linux image, started with cloudlift's own
//! cloud-init instructions.

use super::cache_dir;
use base64::{Engine, prelude::BASE64_STANDARD};
use std::{
    fs,
    path::{Path, PathBuf},
    process::{Child, Command, Stdio},
    sync::{
        Arc, Condvar, Mutex, Once,
        atomic::{AtomicBool, AtomicU8, Ordering::SeqCst},
    },
    time::{Duration, Instant},
};

pub const SSH_PORT: u16 = 42022;

const URL: &str = "https://cdn.amazonlinux.com/al2023/os-images/2023.12.20261219.0/kvm/";
const IMAGE: &str = "al2023-kvm-2023.12.20261219.0-kernel-6.1-x86_64.xfs.gpt.qcow2";
const SHA256: &str = "b6cecd47f1f5c4012c490d6a975fa6135e71eb603b73793d8be6c7163ebd02ff";

/// The published image doesn't contain Docker, unlike the ECS-optimized one that cloudlift uses
/// on AWS. So the tests install it once and keep the result, with a small image to run.
const PREPARED: &str = "al2023-docker-2.qcow2";
const PREPARE: &str = "#cloud-config
runcmd:
  - [sh, -xc, 'dnf -qy install docker zstd && systemctl start docker && docker pull -q public.ecr.aws/docker/library/busybox:stable && docker pull -q alpine/git:v2.56.1@sha256:6b1d697616ee661cada7b2eb3e46202087ccb6aa14cdee2b316b3cf0f2930d06 && sync && systemctl stop docker && rm -f /etc/docker/key.json && cloud-init clean --logs && systemctl enable docker && echo PREPARED-OK > /dev/ttyS0; systemctl poweroff']
";

/// One more startup step: the machine script reads only the start of the uploaded files and fails.
const FAIL_UNPACKING: &str = r#"  - [sed, -i, 's/^files)$/files) head -c 1000000 > \/dev\/null; echo "unpacking failed" >\&2; exit 3/', /usr/local/bin/cloudlift-machine]
ssh_deletekeys:"#;

pub struct Vm {
    pub ip: String,
    dir: PathBuf,
    child: Arc<Mutex<Child>>,
    gone: Arc<AtomicBool>,
}

fn run(c: &mut Command) {
    let out = c.stdin(Stdio::null()).output().unwrap();
    assert!(out.status.success(), "{c:?}: {}", String::from_utf8_lossy(&out.stderr));
}

fn qemu(dir: &Path, disk: &Path, network: &str) -> Child {
    Command::new("qemu-system-x86_64")
        .args(["-enable-kvm", "-cpu", "host", "-m", "1536", "-smp", "2", "-display", "none"])
        .arg("-serial")
        .arg(format!("file:{}", dir.join("serial.log").display()))
        .arg("-drive")
        .arg(format!("file={},if=virtio", disk.display()))
        .arg("-drive")
        .arg(format!("file={},if=virtio,format=raw", dir.join("seed.img").display()))
        .args(["-netdev", network, "-device", "virtio-net-pci,netdev=n"])
        .stdin(Stdio::null())
        .spawn()
        .expect("qemu-system-x86_64 starts")
}

/// The disk with the startup instructions, in the format that cloud-init looks for.
fn write_seed(dir: &Path, user_data: &[u8]) {
    fs::write(dir.join("user-data"), user_data).unwrap();
    fs::write(
        dir.join("meta-data"),
        format!("instance-id: i-{}\n", dir.file_name().unwrap().display()),
    )
    .unwrap();
    let seed = dir.join("seed.img");
    run(Command::new("mkfs.vfat").args(["-C", "-n", "CIDATA"]).arg(&seed).arg("1024"));
    run(Command::new("mcopy")
        .arg("-i")
        .arg(&seed)
        .arg(dir.join("user-data"))
        .arg(dir.join("meta-data"))
        .arg("::"));
}

fn overlay(base: &Path, disk: &Path) {
    run(Command::new("qemu-img")
        .args(["create", "-q", "-f", "qcow2", "-F", "qcow2", "-b"])
        .arg(base)
        .arg(disk));
}

/// Limits how many machines run at once: they need memory.
pub struct Slot(());

static RUNNING: Mutex<u32> = Mutex::new(0);
static FREED: Condvar = Condvar::new();

impl Slot {
    pub fn take() -> Self {
        let running = RUNNING.lock().unwrap_or_else(|e| e.into_inner());
        let mut running = FREED.wait_while(running, |n| *n >= 2).unwrap_or_else(|e| e.into_inner());
        *running += 1;
        Slot(())
    }
}

impl Drop for Slot {
    fn drop(&mut self) {
        *RUNNING.lock().unwrap_or_else(|e| e.into_inner()) -= 1;
        FREED.notify_one();
    }
}

/// Downloads and prepares the image on first use.
pub fn prepare_image() {
    static ONCE: Once = Once::new();
    ONCE.call_once(|| {
        let cache = cache_dir();
        let prepared = cache.join(PREPARED);
        if prepared.exists() {
            return;
        }
        fs::create_dir_all(&cache).unwrap();
        let image = cache.join(IMAGE);
        if !image.exists() {
            let part = cache.join("download.part");
            run(Command::new("curl").args(["-fsSL", "-o"]).arg(&part).arg(format!("{URL}{IMAGE}")));
            let sum = Command::new("sha256sum").arg(&part).output().unwrap();
            assert!(sum.stdout.starts_with(SHA256.as_bytes()), "wrong checksum of {IMAGE}");
            fs::rename(&part, &image).unwrap();
        }
        let dir = cache.join("prepare");
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        write_seed(&dir, PREPARE.as_bytes());
        let disk = dir.join("disk.qcow2");
        overlay(&image, &disk);
        let mut child = qemu(&dir, &disk, "user,id=n");
        let start = Instant::now();
        while child.try_wait().unwrap().is_none() {
            if start.elapsed() > Duration::from_secs(400) {
                let _ = child.kill();
                panic!(
                    "preparing the image took too long, see {}",
                    dir.join("serial.log").display()
                );
            }
            std::thread::sleep(Duration::from_millis(500));
        }
        let log = fs::read(dir.join("serial.log")).unwrap();
        let ok = String::from_utf8_lossy(&log).contains("PREPARED-OK");
        assert!(ok, "preparing the image failed, see {}", dir.join("serial.log").display());
        fs::rename(&disk, &prepared).unwrap();
        fs::remove_dir_all(&dir).unwrap();
    });
}

impl Vm {
    pub fn boot(user_data: &str, fail_unpacking: bool) -> Self {
        // Every machine gets its own local address, so that all can use the same SSH port.
        static NEXT: AtomicU8 = AtomicU8::new(0);
        let n = NEXT.fetch_add(1, SeqCst);
        let ip = format!(
            "127.{}.{}.{}",
            1 + std::process::id() % 200,
            std::process::id() / 200 % 250,
            n + 1
        );
        let dir = std::env::temp_dir().join(format!("cloudlift-vm-{}-{n}", std::process::id()));
        fs::create_dir_all(&dir).unwrap();
        let mut user_data = String::from_utf8(BASE64_STANDARD.decode(user_data).unwrap()).unwrap();
        if fail_unpacking {
            user_data = user_data.replacen("ssh_deletekeys:", FAIL_UNPACKING, 1);
        }
        write_seed(&dir, user_data.as_bytes());
        let disk = dir.join("disk.qcow2");
        overlay(&cache_dir().join(PREPARED), &disk);
        let child = qemu(&dir, &disk, &format!("user,id=n,hostfwd=tcp:{ip}:{SSH_PORT}-:22"));
        Vm { ip, dir, child: Arc::new(Mutex::new(child)), gone: Default::default() }
    }

    /// Resolves when the machine has powered off. Its disk is deleted then, as on AWS.
    pub fn ended(&self) -> impl Future<Output = ()> + Send + 'static {
        let (child, gone, disk) =
            (self.child.clone(), self.gone.clone(), self.dir.join("disk.qcow2"));
        async move {
            while child.lock().unwrap().try_wait().unwrap().is_none() {
                tokio::time::sleep(Duration::from_millis(100)).await;
            }
            fs::remove_file(disk).unwrap();
            gone.store(true, SeqCst);
        }
    }

    pub fn kill(&self) {
        let _ = self.child.lock().unwrap().kill();
    }

    /// Freezes the machine.
    pub fn freeze(&self) {
        let id = self.child.lock().unwrap().id().to_string();
        run(Command::new("kill").args(["-STOP", &id]));
    }

    pub fn resume(&self) {
        let id = self.child.lock().unwrap().id().to_string();
        run(Command::new("kill").args(["-CONT", &id]));
    }

    pub fn is_gone(&self) -> bool {
        self.gone.load(SeqCst)
    }

    pub fn assert_gone(&self) {
        let start = Instant::now();
        while !self.is_gone() {
            assert!(start.elapsed() < Duration::from_secs(5), "a virtual machine is still running");
            std::thread::sleep(Duration::from_millis(50));
        }
    }
}

impl Drop for Vm {
    fn drop(&mut self) {
        let mut child = self.child.lock().unwrap();
        let _ = child.kill();
        let _ = child.wait();
        let _ = fs::remove_dir_all(&self.dir);
    }
}
