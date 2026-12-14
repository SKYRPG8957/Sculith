//! Java ZIPs share one HTTP listener and revision policy. A Java-only ZIP
//! must not enable the shared Bedrock login, registry or plugin bindings.

use super::{
    HTTP_CONNECTIONS, Revisions, SharedPack, SharedResources, filter_optional_packs, invalid_pack,
    prepare, proxy_java_pack_origin, try_edit,
};
use crate::server::Server;
use sculith_config::AdvancedConfiguration;
use sculith_packs::bundle::Archive;
use std::{
    io,
    path::Path,
    sync::{Arc, Mutex, RwLock},
};
use tokio::sync::Semaphore;
use uuid::Uuid;

pub struct StandaloneJava {
    revisions: RwLock<Revisions<JavaFile, std::path::PathBuf>>,
    editing: Mutex<()>,
    http_slots: Semaphore,
}

struct JavaFile {
    id: Uuid,
    path: String,
    archive: Archive,
}

impl JavaFile {
    fn load(file: &Path) -> io::Result<Self> {
        let archive = Archive::read_java(file).map_err(invalid_pack)?;
        // Operators may move or rename the archive. Only the contents identify it.
        let id = Uuid::new_v3(&Uuid::NAMESPACE_URL, &archive.sha256);
        let path = download_path(id, &archive);
        Ok(Self { id, path, archive })
    }
}

pub(super) fn download_path(id: Uuid, archive: &Archive) -> String {
    format!("/sculith/packs/{id}/{}.zip", archive.sha1)
}

// Keep the owner alive between the login offer and the HTTP request. This
// also gives in-progress downloads the same retention limit as both editions.
pub trait JavaArchive: Send + Sync {
    fn path(&self) -> &str;
    fn id(&self) -> Uuid;
    fn archive(&self) -> &Archive;
    fn java_url(&self, address: &str, port: u16) -> io::Result<String> {
        super::java_url(self.path(), address, port)
    }
    fn java_proxy_url(&self, origin: &str) -> io::Result<String> {
        let mut url = proxy_java_pack_origin(origin)?;
        url.set_path(self.path());
        Ok(url.to_string())
    }
}

impl JavaArchive for SharedPack {
    fn path(&self) -> &str {
        &self.java_path
    }
    fn id(&self) -> Uuid {
        self.bundle.java_id
    }
    fn archive(&self) -> &Archive {
        &self.bundle.java
    }
}

impl JavaArchive for JavaFile {
    fn path(&self) -> &str {
        &self.path
    }
    fn id(&self) -> Uuid {
        self.id
    }
    fn archive(&self) -> &Archive {
        &self.archive
    }
}

pub trait JavaHost: Send + Sync {
    fn slots(&self) -> &Semaphore;
    fn resolve(&self, path: Option<&str>) -> Option<Arc<dyn JavaArchive>>;
}

impl JavaHost for SharedResources {
    fn slots(&self) -> &Semaphore {
        &self.http_slots
    }
    fn resolve(&self, path: Option<&str>) -> Option<Arc<dyn JavaArchive>> {
        if self.external_java {
            return None;
        }
        let revisions = self
            .revisions
            .read()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        Some(revisions.resolve(path)?)
    }
}

impl JavaHost for StandaloneJava {
    fn slots(&self) -> &Semaphore {
        &self.http_slots
    }
    fn resolve(&self, path: Option<&str>) -> Option<Arc<dyn JavaArchive>> {
        let revisions = self
            .revisions
            .read()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        Some(revisions.resolve(path)?)
    }
}

impl StandaloneJava {
    pub(crate) fn reload(&self) -> io::Result<Uuid> {
        let _editing = try_edit(&self.editing)?;
        let path = self
            .revisions
            .read()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .source
            .clone();
        let file = JavaFile::load(&path)?;
        let id = file.id;
        let mut revisions = self
            .revisions
            .write()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if revisions.active.id != id {
            revisions.publish(Arc::new(file))?;
        }
        Ok(id)
    }
}

impl Server {
    pub(crate) fn java_host(&self) -> Option<&dyn JavaHost> {
        if let Some(shared) = self.shared_resources.as_deref() {
            return Some(shared);
        }
        Some(self.standalone_java.as_deref()?)
    }
}

pub async fn prepare_server(
    config: &mut AdvancedConfiguration,
) -> io::Result<(Option<Arc<SharedResources>>, Option<Arc<StandaloneJava>>)> {
    let Some(local) = config
        .resource_pack
        .shared
        .as_ref()
        .filter(|pack| pack.source.as_os_str().is_empty())
    else {
        return Ok((prepare(config).await?, None));
    };
    if local.java_pack.as_os_str().is_empty()
        || local.encrypt
        || !local.mapping.as_os_str().is_empty()
    {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "without a Bedrock source, set java_pack and omit encryption and mapping",
        ));
    }
    let java = &mut config.resource_pack.java;
    if java.enabled {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "choose a local Java ZIP or an external Java URL",
        ));
    }
    if config.networking.proxy.enabled && config.networking.java.enabled {
        proxy_java_pack_origin(&java.url)?;
    }
    let source = local.java_pack.clone();
    let (source, file) =
        tokio::task::spawn_blocking(move || JavaFile::load(&source).map(|file| (source, file)))
            .await
            .map_err(io::Error::other)??;
    filter_optional_packs(&mut config.resource_pack.bedrock).await?;
    java.enabled = true;
    java.force = local.required;
    java.sha1.clone_from(&file.archive.sha1);
    tracing::info!(id = %file.id, "Loaded Java resource pack");
    let local = StandaloneJava {
        revisions: RwLock::new(Revisions {
            source,
            active: Arc::new(file),
            retired: Vec::new(),
        }),
        editing: Mutex::new(()),
        http_slots: Semaphore::new(HTTP_CONNECTIONS),
    };
    Ok((None, Some(Arc::new(local))))
}
