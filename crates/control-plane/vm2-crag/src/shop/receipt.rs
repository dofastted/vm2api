//! Shop receipt keys (`admin/crag-shop-receipt.mjs`): one 32-byte secret in
//! `<data>/crag-shop-private/receipt.key` (0600 in a 0700 directory, every ancestor owned by
//! root or us and not group/other writable, on a local POSIX filesystem). Every order the
//! supplier sees is referenced by `HMAC-SHA256(key, "order-receipt:" + order_id)` (base64url),
//! never by the order id itself.

use crate::env::HostEnv;
use crate::fsx;
use hmac::{Hmac, Mac};
use sha2::Sha256;
use std::future::Future;
use std::io::{Read, Write};
use std::os::fd::OwnedFd;
use std::path::Path;

const LOCAL_FS: [u32; 6] = [
    0xef53, 0x794c7630, 0x58465342, 0x9123683e, 0x2fc12fc1, 0xf2f52010,
];

fn err(msg: &str) -> std::io::Error {
    std::io::Error::other(msg.to_string())
}

fn read_key(dir: &OwnedFd, uid: u32) -> std::io::Result<Vec<u8>> {
    let fd = fsx::openat(
        dir,
        "receipt.key",
        libc::O_RDONLY | libc::O_NOFOLLOW | libc::O_NONBLOCK,
        0,
    )?;
    let mut f = std::fs::File::from(fd);
    let st = fsx::fstat(&f)?;
    if !st.is_file() || st.uid != uid || st.mode & 0o7777 != 0o600 || st.size != 32 {
        return Err(err("unsafe receipt key"));
    }
    let mut key = vec![0u8; 32];
    f.read_exact(&mut key)
        .map_err(|_| err("invalid receipt key"))?;
    Ok(key)
}

/// `loadOrderReceiptKey(dataDir, hasOrders)`; `has_orders` is only awaited when the key file is
/// missing (another process may just have published it and reserved the first order).
pub async fn load_order_receipt_key<F>(
    data_dir: &Path,
    env: &HostEnv,
    has_orders: F,
) -> std::io::Result<Vec<u8>>
where
    F: Future<Output = bool>,
{
    let absolute = fsx::resolve(data_dir);
    if !env.linux || fsx::is_drvfs(&absolute) {
        return Err(err("private storage required"));
    }
    let uid = env.uid;
    let last = fsx::walk_dirs(&absolute, |fd| {
        let st = fsx::fstat_fd(fd)?;
        let sticky_root = st.uid == 0 && st.mode & 0o1000 != 0;
        if (st.uid != 0 && st.uid != uid) || (st.mode & 0o022 != 0 && !sticky_root) {
            return Err(err("unsafe data path"));
        }
        Ok(())
    })?;
    match (env.fs_magic)(&absolute) {
        Some(m) if LOCAL_FS.contains(&m) => {}
        _ => return Err(err("unsupported private filesystem")),
    }
    let private_path = absolute.join("crag-shop-private");
    {
        use std::os::unix::fs::DirBuilderExt;
        match std::fs::DirBuilder::new().mode(0o700).create(&private_path) {
            Ok(()) => {}
            Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => {}
            Err(e) => return Err(e),
        }
    }
    let private = fsx::openat(&last, "crag-shop-private", fsx::DIR_FLAGS, 0)?;
    let st = fsx::fstat_fd(&private)?;
    if st.uid != uid || st.mode & 0o7777 != 0o700 {
        return Err(err("unsafe private directory"));
    }
    let key = match read_key(&private, uid) {
        Ok(k) => k,
        Err(e) if fsx::is_enoent(&e) => {
            if has_orders.await {
                read_key(&private, uid)?
            } else {
                let temp = format!(".receipt-{}", env.random_uuid());
                let tfd = fsx::openat(
                    &private,
                    &temp,
                    libc::O_WRONLY | libc::O_CREAT | libc::O_EXCL,
                    0o600,
                )?;
                let mut tf = std::fs::File::from(tfd);
                let result: std::io::Result<()> = (|| {
                    use std::os::unix::fs::PermissionsExt;
                    tf.set_permissions(std::fs::Permissions::from_mode(0o600))?;
                    tf.write_all(&env.random_bytes(32))?;
                    tf.sync_all()?;
                    match std::fs::hard_link(
                        private_path.join(&temp),
                        private_path.join("receipt.key"),
                    ) {
                        Ok(()) => Ok(()),
                        Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => Ok(()),
                        Err(e) => Err(e),
                    }
                })();
                drop(tf);
                std::fs::remove_file(private_path.join(&temp))?;
                result?;
                read_key(&private, uid)?
            }
        }
        Err(e) => return Err(e),
    };
    std::fs::File::from(private).sync_all()?;
    std::fs::File::from(last).sync_all()?;
    Ok(key)
}

/// `deriveOrderReceipt(key, orderId)`.
pub fn derive_order_receipt(key: &[u8], order_id: &str) -> String {
    let mut mac = <Hmac<Sha256> as Mac>::new_from_slice(key)
        .unwrap_or_else(|_| unreachable!("hmac takes any key length"));
    mac.update(format!("order-receipt:{order_id}").as_bytes());
    crate::js::b64url(&mac.finalize().into_bytes())
}

/// `HMAC-SHA256(key, "CRAG-SHOP-COUPON\0" + coupon)` hex (the stored coupon digest).
pub fn coupon_digest(key: &[u8], coupon: &str) -> String {
    let mut mac = <Hmac<Sha256> as Mac>::new_from_slice(key)
        .unwrap_or_else(|_| unreachable!("hmac takes any key length"));
    mac.update(b"CRAG-SHOP-COUPON\0");
    mac.update(coupon.as_bytes());
    hex::encode(mac.finalize().into_bytes())
}
