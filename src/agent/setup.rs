//! `agent init`: prepares a volume directory for a new agent.
//!
//! ```text
//! <directory>/agent.toml               the settings, for the owner to change
//! <directory>/tls/ca.{crt,key}         signs the two other certificates and nothing else
//! <directory>/tls/agent.{crt,key}      with which the agent identifies itself
//! <directory>/tls/controller.{crt,key} the only certificate that the agent accepts
//! <directory>/kubernetes-secret.yaml   what the controller needs, for `kubectl apply`
//! ```
//!
//! The marker of the directory is written after all of them, see [`VolumeFiles::initialise_with`].

use std::fs::File;
use std::net::{IpAddr, SocketAddr};
use std::path::{Path, PathBuf};
use std::time::{Duration, SystemTime};

use ipnet::IpNet;
use rcgen::{
    BasicConstraints, CertificateParams, DnType, ExtendedKeyUsagePurpose, IsCa, Issuer, KeyPair,
    KeyUsagePurpose,
};
use thiserror::Error;

use super::files::{self, FilesError, VolumeFiles};
use super::lock::{DirectoryLock, LockError};
use super::settings::{AgentSettings, SETTINGS_FILE, SettingsError};
use crate::names::AGENT_TLS_NAME;
use crate::nft;

pub(super) const TLS_DIRECTORY: &str = "tls";
pub(super) const AUTHORITY_CERTIFICATE: &str = "ca.crt";
pub(super) const AGENT_CERTIFICATE: &str = "agent.crt";
pub(super) const AGENT_KEY: &str = "agent.key";
pub(super) const CONTROLLER_CERTIFICATE: &str = "controller.crt";

/// The file for `kubectl apply`.
pub const SECRET_FILE: &str = "kubernetes-secret.yaml";
/// The Helm chart expects a Secret with this name.
const SECRET_NAME: &str = "ugreen-csi-agent";

/// Ten years. Nothing renews the certificates.
const VALIDITY: Duration = Duration::from_secs(3653 * 24 * 60 * 60);

#[derive(Debug, Error)]
pub enum SetupError {
    #[error(transparent)]
    Settings(#[from] SettingsError),
    #[error("cannot create the certificates: {0}")]
    Certificates(#[from] rcgen::Error),
    #[error(
        "{} exists, so this directory belongs to an agent already, and nothing was changed. Everything that \
         `agent init` creates is there. If an earlier `agent init` has reported an error, only its last step \
         was affected, and that is done now: `agent run` can use the directory",
        marker.display()
    )]
    AlreadyDone { marker: PathBuf },
    #[error(
        "{} exists, so this directory belongs to an agent already, and nothing was changed. But these files are \
         missing: {}. Bring them back from a backup. Only if the agent has no volumes yet, you can delete {} \
         instead and run `agent init` again",
        marker.display(), missing_files.join(", "), marker.display()
    )]
    AlreadyDoneButDamaged {
        marker: PathBuf,
        missing_files: Vec<String>,
    },
    #[error(
        "there is something with the name {}, but the agent needs this name for a file of its own. Move it away \
         and run `agent init` again",
        path.display()
    )]
    SpareNameTaken { path: PathBuf },
    #[error(
        "{} is in use for something else, and nothing was changed. Give `agent init` a directory that does not exist \
         yet or is empty",
        path.display()
    )]
    DirectoryInUse { path: PathBuf },
    #[error(transparent)]
    Lock(#[from] LockError),
    #[error(transparent)]
    Files(FilesError),
}

/// Prepares a directory for a new agent. `clients` are the addresses or networks of the cluster nodes.
pub fn init(
    directory: &Path,
    storage_address: IpAddr,
    clients: &[IpNet],
) -> Result<(), SetupError> {
    // Everything that can be wrong with the arguments comes before the first change.
    let settings_text = settings_text(storage_address, clients);
    let settings = AgentSettings::from_text(directory, &settings_text)?;
    let certificates = NewCertificates::create()?;

    let explained = |error| explain(directory, error);
    // The lock needs the directory, and keeps an agent away that has lost its marker but still runs.
    VolumeFiles::prepare(directory).map_err(explained)?;
    let _lock = DirectoryLock::take(directory)?;
    VolumeFiles::initialise_with(directory, || {
        files::write_file(directory, SETTINGS_FILE, settings_text.as_bytes())?;
        let tls_directory = directory.join(TLS_DIRECTORY);
        files::make_private_directory(&tls_directory)?;
        for (name, content) in certificates.files() {
            files::write_file(&tls_directory, name, content.as_bytes())?;
        }
        let secret = secret_text(
            SocketAddr::new(storage_address, settings.agent_port),
            &certificates,
        );
        files::write_file(directory, SECRET_FILE, secret.as_bytes())
    })
    .map_err(explained)?;
    Ok(())
}

/// Says what the owner can do about an error.
fn explain(directory: &Path, error: FilesError) -> SetupError {
    if let FilesError::MarkerExists { path: marker } = error {
        return already_done(directory, marker);
    }
    if let FilesError::SpareNameTaken { path } = error {
        return SetupError::SpareNameTaken { path };
    }
    // Not for the directory `volumes` in it: nobody should empty that.
    if matches!(&error, FilesError::DirectoryInUse { path } if path == directory) {
        return SetupError::DirectoryInUse {
            path: directory.to_path_buf(),
        };
    }
    SetupError::Files(error)
}

fn already_done(directory: &Path, marker: PathBuf) -> SetupError {
    let tls_files = NewCertificates::FILES.map(|name| format!("{TLS_DIRECTORY}/{name}"));
    let missing_files: Vec<String> = [SETTINGS_FILE, SECRET_FILE]
        .map(str::to_string)
        .into_iter()
        .chain(tls_files)
        .filter(|name| !directory.join(name).exists())
        .collect();
    if !missing_files.is_empty() {
        return SetupError::AlreadyDoneButDamaged {
            marker,
            missing_files,
        };
    }
    // The step that may have failed in an earlier run, after the marker was visible.
    match File::open(directory).and_then(|directory| directory.sync_all()) {
        Ok(()) => SetupError::AlreadyDone { marker },
        Err(source) => SetupError::Files(FilesError::System {
            action: "sync",
            path: directory.to_path_buf(),
            source,
        }),
    }
}

fn settings_text(storage_address: IpAddr, clients: &[IpNet]) -> String {
    let clients: Vec<String> = clients
        .iter()
        .map(|client| format!("\"{}\"", nft::address_or_network(client)))
        .collect();
    format!(
        "\
# The settings of the ugreen-csi agent. Restart its container after a change.

# The fixed IP address of this NAS, under which the cluster nodes reach it. Before you change this or nvme_port,
# detach all volumes. {SECRET_FILE} contains this address and agent_port, so change them there as well, and
# apply it to the cluster again.
storage_address = \"{storage_address}\"

# The TCP ports for the volumes and for the controller.
nvme_port = 4420
agent_port = 7420

# The addresses or networks of the cluster nodes. Nobody else reaches the two ports.
allowed_clients = [{}]

# \"managed\": the agent keeps a firewall table of its own for this. \"external\": you make sure of it yourself. The
# agent then removes its table when it starts, and allowed_clients has no effect.
firewall = \"managed\"
",
        clients.join(", ")
    )
}

fn secret_text(agent_address: SocketAddr, certificates: &NewCertificates) -> String {
    let indented =
        |pem: &str| -> String { pem.lines().map(|line| format!("    {line}\n")).collect() };
    format!(
        "\
# Lets the controller of ugreen-csi use the agent on the NAS. Whoever has this file can read and delete all volumes.
apiVersion: v1
kind: Secret
metadata:
  name: {SECRET_NAME}
type: Opaque
stringData:
  address: \"{agent_address}\"
  ca.crt: |
{}  tls.crt: |
{}  tls.key: |
{}",
        indented(&certificates.authority.certificate),
        indented(&certificates.controller.certificate),
        indented(&certificates.controller.key),
    )
}

/// A certificate and its key as PEM.
pub(super) struct Identity {
    pub(super) certificate: String,
    pub(super) key: String,
}

/// Everything that `agent init` puts into the directory `tls`.
struct NewCertificates {
    authority: Identity,
    agent: Identity,
    controller: Identity,
}

impl NewCertificates {
    const FILES: [&str; 6] = [
        AUTHORITY_CERTIFICATE,
        "ca.key",
        AGENT_CERTIFICATE,
        AGENT_KEY,
        CONTROLLER_CERTIFICATE,
        "controller.key",
    ];

    fn create() -> Result<Self, rcgen::Error> {
        let authority = Authority::create()?;
        Ok(Self {
            agent: authority.issue_for_agent()?,
            controller: authority.issue_for_controller()?,
            authority: authority.identity,
        })
    }

    /// The content of the files in the same order as in [`Self::FILES`].
    fn files(&self) -> impl Iterator<Item = (&'static str, &str)> {
        let contents = [&self.authority, &self.agent, &self.controller]
            .into_iter()
            .flat_map(|identity| [identity.certificate.as_str(), identity.key.as_str()]);
        Self::FILES.into_iter().zip(contents)
    }
}

/// Signs the certificates of one installation.
pub(super) struct Authority {
    pub(super) identity: Identity,
    issuer: Issuer<'static, KeyPair>,
}

impl Authority {
    pub(super) fn create() -> Result<Self, rcgen::Error> {
        let mut parameters = parameters("ugreen-csi certificate authority", Vec::new())?;
        // It signs machines, never another authority.
        parameters.is_ca = IsCa::Ca(BasicConstraints::Constrained(0));
        parameters.key_usages = vec![KeyUsagePurpose::KeyCertSign, KeyUsagePurpose::CrlSign];
        let key = KeyPair::generate()?;
        Ok(Self {
            identity: Identity {
                certificate: parameters.self_signed(&key)?.pem(),
                key: key.serialize_pem(),
            },
            issuer: Issuer::new(parameters, key),
        })
    }

    pub(super) fn issue_for_agent(&self) -> Result<Identity, rcgen::Error> {
        let parameters = parameters("ugreen-csi agent", vec![AGENT_TLS_NAME.to_string()])?;
        self.issue(parameters, ExtendedKeyUsagePurpose::ServerAuth)
    }

    /// The agent accepts only the one whose certificate lies in its directory.
    pub(super) fn issue_for_controller(&self) -> Result<Identity, rcgen::Error> {
        let parameters = parameters("ugreen-csi controller", Vec::new())?;
        self.issue(parameters, ExtendedKeyUsagePurpose::ClientAuth)
    }

    fn issue(
        &self,
        mut parameters: CertificateParams,
        purpose: ExtendedKeyUsagePurpose,
    ) -> Result<Identity, rcgen::Error> {
        parameters.key_usages = vec![KeyUsagePurpose::DigitalSignature];
        parameters.extended_key_usages = vec![purpose];
        let key = KeyPair::generate()?;
        Ok(Identity {
            certificate: parameters.signed_by(&key, &self.issuer)?.pem(),
            key: key.serialize_pem(),
        })
    }
}

fn parameters(
    common_name: &str,
    dns_names: Vec<String>,
) -> Result<CertificateParams, rcgen::Error> {
    let mut parameters = CertificateParams::new(dns_names)?;
    parameters
        .distinguished_name
        .push(DnType::CommonName, common_name);
    // `not_before` stays at the library's value, which is decades ago. A Raspberry Pi has no clock that runs while it
    // is off, so after its start it can be in the past for a while.
    parameters.not_after = (SystemTime::now() + VALIDITY).into();
    Ok(parameters)
}

#[cfg(test)]
pub(super) mod tests {
    use std::collections::BTreeMap;
    use std::fs;
    use std::os::unix::fs::PermissionsExt;

    use tempfile::TempDir;

    use super::*;
    use crate::agent::lock::tests::take_after_release;
    use crate::agent::settings::{Firewall, parse_client};

    const STORAGE_ADDRESS: &str = "192.0.2.10";

    fn init_in(directory: &Path) -> Result<(), SetupError> {
        init_with(
            directory,
            STORAGE_ADDRESS,
            &["192.0.2.11", "198.51.100.0/24"],
        )
    }

    fn init_with(
        directory: &Path,
        storage_address: &str,
        clients: &[&str],
    ) -> Result<(), SetupError> {
        let clients: Vec<IpNet> = clients
            .iter()
            .map(|client| parse_client(client).unwrap())
            .collect();
        init(directory, storage_address.parse().unwrap(), &clients)?;
        drop(take_after_release(directory).unwrap());
        Ok(())
    }

    /// The path and the mode of everything in a directory, sorted.
    fn entries_of(directory: &Path) -> BTreeMap<String, u32> {
        let mut entries = BTreeMap::new();
        for entry in fs::read_dir(directory).unwrap() {
            let entry = entry.unwrap();
            let metadata = entry.metadata().unwrap();
            let name = entry.file_name().into_string().unwrap();
            if metadata.is_dir() {
                let inner = entries_of(&entry.path());
                entries.extend(
                    inner
                        .into_iter()
                        .map(|(inner_name, mode)| (format!("{name}/{inner_name}"), mode)),
                );
            }
            entries.insert(name, metadata.permissions().mode() & 0o777);
        }
        entries
    }

    fn read(directory: &TempDir, name: &str) -> String {
        fs::read_to_string(directory.path().join(name)).unwrap()
    }

    /// The fields of `stringData`, as far as this program writes them.
    pub(in crate::agent) fn secret_fields(secret: &str) -> BTreeMap<String, String> {
        let (_, data) = secret.split_once("stringData:\n").unwrap();
        let mut fields = BTreeMap::new();
        let mut current = String::new();
        for line in data.lines() {
            if let Some(content) = line.strip_prefix("    ") {
                let field: &mut String = fields.get_mut(&current).unwrap();
                field.push_str(&format!("{content}\n"));
                continue;
            }
            let (name, value) = line.trim().split_once(": ").unwrap();
            current = name.to_string();
            let value = if value == "|" {
                ""
            } else {
                value.trim_matches('"')
            };
            fields.insert(current.clone(), value.to_string());
        }
        fields
    }

    #[test]
    fn init_creates_what_agent_and_controller_need_and_nobody_else_can_read() {
        let parent = tempfile::tempdir().unwrap();
        let directory = parent.path().join("ugreen-csi");
        init_in(&directory).unwrap();

        let private_file = 0o600;
        let private_directory = 0o700;
        let expected = [
            ("agent.lock", private_file),
            ("agent.toml", private_file),
            ("kubernetes-secret.yaml", private_file),
            ("marker.json", private_file),
            ("tls", private_directory),
            ("tls/agent.crt", private_file),
            ("tls/agent.key", private_file),
            ("tls/ca.crt", private_file),
            ("tls/ca.key", private_file),
            ("tls/controller.crt", private_file),
            ("tls/controller.key", private_file),
            ("volumes", private_directory),
        ];
        let expected = expected.map(|(name, mode)| (name.to_string(), mode));
        assert_eq!(entries_of(&directory), BTreeMap::from(expected));

        VolumeFiles::open(&directory).unwrap();
        assert_eq!(
            AgentSettings::load(&directory).unwrap(),
            AgentSettings {
                directory,
                storage_address: STORAGE_ADDRESS.parse().unwrap(),
                nvme_port: 4420,
                agent_port: 7420,
                allowed_clients: ["192.0.2.11/32", "198.51.100.0/24"]
                    .map(|client| client.parse().unwrap())
                    .to_vec(),
                firewall: Firewall::Managed,
            }
        );
    }

    #[test]
    fn secret_contains_what_the_controller_needs() {
        for (storage_address, client, agent_address) in [
            (STORAGE_ADDRESS, "192.0.2.11", "192.0.2.10:7420"),
            ("2001:db8:1::10", "2001:db8:1::/64", "[2001:db8:1::10]:7420"),
        ] {
            let directory = tempfile::tempdir().unwrap();
            init_with(directory.path(), storage_address, &[client]).unwrap();
            let secret = read(&directory, SECRET_FILE);
            assert!(secret.contains("\nkind: Secret\nmetadata:\n  name: ugreen-csi-agent\n"));
            assert!(!secret.contains("namespace"));
            let expected = [
                ("address", agent_address.to_string()),
                ("ca.crt", read(&directory, "tls/ca.crt")),
                ("tls.crt", read(&directory, "tls/controller.crt")),
                ("tls.key", read(&directory, "tls/controller.key")),
            ];
            let expected = expected.map(|(name, value)| (name.to_string(), value));
            assert_eq!(secret_fields(&secret), BTreeMap::from(expected));
        }
    }

    #[test]
    fn wrong_arguments_change_nothing() {
        let parent = tempfile::tempdir().unwrap();
        let directory = parent.path().join("ugreen-csi");
        for (storage_address, clients) in [
            ("0.0.0.0", vec!["192.0.2.11"]),
            ("::ffff:192.0.2.10", vec!["192.0.2.11"]),
            (STORAGE_ADDRESS, vec!["2001:db8:1::11"]),
            (STORAGE_ADDRESS, vec![]),
        ] {
            let error = init_with(&directory, storage_address, &clients).unwrap_err();
            assert!(matches!(error, SetupError::Settings(_)), "{error}");
        }
        assert!(!directory.exists());
    }

    #[test]
    fn repeated_init_changes_nothing_and_says_whether_everything_is_there() {
        let directory = tempfile::tempdir().unwrap();
        init_in(directory.path()).unwrap();
        let files = ["agent.toml", "marker.json", "tls/ca.crt", SECRET_FILE];
        let before = files.map(|name| read(&directory, name));

        let error = init_in(directory.path()).unwrap_err();
        assert!(matches!(error, SetupError::AlreadyDone { .. }), "{error}");
        assert!(
            error
                .to_string()
                .contains("`agent run` can use the directory")
        );
        assert_eq!(files.map(|name| read(&directory, name)), before);

        fs::remove_file(directory.path().join("agent.toml")).unwrap();
        fs::remove_file(directory.path().join("tls/agent.key")).unwrap();
        let error = init_in(directory.path()).unwrap_err().to_string();
        assert!(
            error.contains("missing: agent.toml, tls/agent.key."),
            "{error}"
        );
        assert!(!directory.path().join("agent.toml").exists());
    }

    #[test]
    fn interrupted_init_can_be_repeated() {
        let directory = tempfile::tempdir().unwrap();
        init_in(directory.path()).unwrap();
        // The marker is written last.
        fs::remove_file(directory.path().join("marker.json")).unwrap();
        fs::remove_file(directory.path().join("tls/controller.key")).unwrap();
        fs::write(directory.path().join("tls/agent.crt.new"), "-----BEG").unwrap();
        let old_authority = read(&directory, "tls/ca.crt");

        init_with(directory.path(), "192.0.2.20", &["192.0.2.11"]).unwrap();
        assert_ne!(read(&directory, "tls/ca.crt"), old_authority);
        let secret = secret_fields(&read(&directory, SECRET_FILE));
        assert_eq!(secret["address"], "192.0.2.20:7420");
        assert_eq!(secret["ca.crt"], read(&directory, "tls/ca.crt"));
        assert_eq!(secret["tls.key"], read(&directory, "tls/controller.key"));
    }

    /// For example the private directory of another service, given by mistake.
    #[test]
    fn private_directory_of_somebody_else_stays_as_it_is() {
        for foreign_file in ["tls/ca.key", "agent.toml", "spare", "data"] {
            let directory = tempfile::tempdir().unwrap();
            fs::set_permissions(directory.path(), fs::Permissions::from_mode(0o700)).unwrap();
            let foreign_path = directory.path().join(foreign_file);
            let parent = foreign_path.parent().unwrap();
            fs::create_dir_all(parent).unwrap();
            fs::set_permissions(parent, fs::Permissions::from_mode(0o700)).unwrap();
            fs::write(&foreign_path, "somebody's data").unwrap();
            let before = entries_of(directory.path());

            let error = init_in(directory.path()).unwrap_err().to_string();
            assert!(error.contains(directory.path().to_str().unwrap()));
            assert!(error.contains("does not exist yet or is empty"), "{error}");
            assert_eq!(entries_of(directory.path()), before);
            assert_eq!(read(&directory, foreign_file), "somebody's data");
        }
    }

    #[test]
    fn foreign_file_with_the_name_of_the_spare_is_explained() {
        let directory = tempfile::tempdir().unwrap();
        // An earlier `agent init` has come no further than this.
        drop(DirectoryLock::take(directory.path()).unwrap());
        let spare = directory.path().join("spare");
        fs::write(&spare, "somebody's data").unwrap();
        fs::set_permissions(directory.path(), fs::Permissions::from_mode(0o700)).unwrap();
        let error = init_in(directory.path()).unwrap_err();
        assert!(
            matches!(error, SetupError::SpareNameTaken { .. }),
            "{error}"
        );
        let error = error.to_string();
        assert!(error.contains(spare.to_str().unwrap()), "{error}");
        assert!(error.contains("Move it away and run `agent init` again"));
        assert!(!directory.path().join("agent.toml").exists());

        fs::remove_file(spare).unwrap();
        init_in(directory.path()).unwrap();
    }

    /// Also if somebody has deleted the marker below it.
    #[test]
    fn init_does_not_run_beside_an_agent() {
        let directory = tempfile::tempdir().unwrap();
        init_in(directory.path()).unwrap();
        let _agent = DirectoryLock::take(directory.path()).unwrap();
        fs::remove_file(directory.path().join("marker.json")).unwrap();
        let settings = read(&directory, "agent.toml");

        let error = init_with(directory.path(), "192.0.2.20", &["192.0.2.11"]).unwrap_err();
        assert!(
            matches!(error, SetupError::Lock(LockError::Held { .. })),
            "{error}"
        );
        assert_eq!(read(&directory, "agent.toml"), settings);
    }
}
