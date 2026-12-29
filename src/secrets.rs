//! Sealing of secret values. Encrypted to the server's key and, when set up, to a recovery key whose
//! private half is never on the server. This protects copies and backups, not a server taken over.
use anyhow::{Context, Result, anyhow, bail};
use std::{io::Write, os::unix::fs::OpenOptionsExt, path::Path};

pub struct Vault { key: age::pq::Identity, recovery: Option<age::pq::Recipient> }

/// 32 random bytes as text that is safe in URLs and shells.
pub fn random() -> String { let mut b = [0u8; 32]; getrandom::fill(&mut b).expect("the system has no randomness"); hex::encode(b) }

impl Vault {
    pub fn open(dir: &Path) -> Result<Vault> {
        use age::secrecy::ExposeSecret;
        let (f, r) = (dir.join("server.key"), dir.join("recovery.pub"));
        let key = match std::fs::read_to_string(&f) {
            Ok(t) => t.trim().parse().map_err(|e| anyhow!("{}: {e}", f.display()))?,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
                if dir.join("orbit.db").exists() { bail!("{} is missing but Orbit's records exist: put the key back; a new one could not read the stored secrets", f.display()) }
                let k = age::pq::Identity::generate();
                let mut o = std::fs::OpenOptions::new().write(true).create_new(true).mode(0o600).open(&f).with_context(|| format!("create {}", f.display()))?;
                writeln!(o, "{}", k.to_string().expose_secret())?; o.sync_all()?; k
            }
            Err(e) => return Err(e.into()),
        };
        let recovery = match std::fs::read_to_string(&r) { Ok(t) => Some(t.trim().parse().map_err(|e| anyhow!("{}: {e}", r.display()))?), Err(e) if e.kind() == std::io::ErrorKind::NotFound => None, Err(e) => return Err(e.into()) };
        Ok(Vault { key, recovery })
    }
    pub fn seal(&self, v: &str) -> Result<Vec<u8>> {
        let me = self.key.to_public(); let to = std::iter::once(&me as &dyn age::Recipient).chain(self.recovery.iter().map(|r| r as &dyn age::Recipient));
        let mut out = vec![]; let mut w = age::Encryptor::with_recipients(to)?.wrap_output(&mut out)?; w.write_all(v.as_bytes())?; w.finish()?; Ok(out)
    }
    pub fn open_bytes(&self, b: &[u8]) -> Result<Vec<u8>> { Ok(age::decrypt(&self.key, b)?) }
}
impl Vault { pub fn open_text(&self, b: &[u8]) -> Result<String> { Ok(String::from_utf8(self.open_bytes(b)?)?) } }

#[cfg(test)]
mod tests {
    use super::*;
    #[test] fn sealed_values_open_only_with_a_right_key_and_the_key_is_private() {
        use std::os::unix::fs::PermissionsExt;
        let d = std::env::temp_dir().join(format!("orbit-t-{}", random())); std::fs::create_dir(&d).unwrap();
        let rec = age::pq::Identity::generate(); std::fs::write(d.join("recovery.pub"), rec.to_public().to_string()).unwrap();
        let v = Vault::open(&d).unwrap(); let s = v.seal("p@ss\nword").unwrap();
        assert!(!s.windows(4).any(|w| w == b"p@ss"));
        assert_eq!(Vault::open(&d).unwrap().open_text(&s).unwrap(), "p@ss\nword");
        assert_eq!(age::decrypt(&rec, &s).unwrap(), b"p@ss\nword");
        assert!(age::decrypt(&age::pq::Identity::generate(), &s).is_err());
        assert_eq!(std::fs::metadata(d.join("server.key")).unwrap().permissions().mode() & 0o777, 0o600);
        // a lost key must stop Orbit, not be replaced silently
        std::fs::write(d.join("orbit.db"), "").unwrap(); std::fs::remove_file(d.join("server.key")).unwrap(); assert!(Vault::open(&d).is_err());
        std::fs::remove_dir_all(&d).unwrap();
    }
}
