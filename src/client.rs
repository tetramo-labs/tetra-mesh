use crate::sharing::{Catalog, Kind, Upload};
use anyhow::{Context, Result, bail, ensure};
use serde::{Deserialize, Serialize, de::DeserializeOwned};
use std::{
    path::{Path, PathBuf},
    time::Duration,
};
use tokio::{
    io::{AsyncReadExt, AsyncWriteExt},
    net::UnixStream,
    time::timeout,
};

#[derive(Serialize, Deserialize)]
pub(crate) enum Request {
    Info,
    List,
    AcceptDesktop {
        peer: String,
    },
    ConnectDesktop {
        peer: String,
    },
    Open {
        peer: String,
        service: String,
        upload: Option<Upload>,
    },
}

#[derive(Serialize, Deserialize)]
pub(crate) enum Reply {
    Info(Info),
    List(Vec<Device>),
    Ready(Kind),
    Guest(String),
    Saved,
    Error(String),
}

#[derive(Serialize, Deserialize)]
pub(crate) struct Info {
    #[serde(default)]
    pub tetramote: bool,
    pub pid: u32,
    pub version: String,
    pub executable: PathBuf,
}

#[derive(Serialize, Deserialize, Debug)]
pub struct Device {
    pub id: String,
    pub name: String,
    pub path: String,
    pub services: Catalog,
    #[serde(default)]
    pub tetramote: bool,
}

pub(crate) async fn write(socket: &mut UnixStream, msg: &impl Serialize) -> Result<()> {
    let bytes = serde_json::to_vec(msg)?;
    ensure!(bytes.len() <= 1048576, "message too long");
    socket.write_u32(bytes.len() as u32).await?;
    socket.write_all(&bytes).await?;
    Ok(())
}

pub(crate) async fn read<T: DeserializeOwned>(socket: &mut UnixStream) -> Result<T> {
    timeout(Duration::from_secs(60), async {
        let n = socket.read_u32().await? as usize;
        ensure!(n <= 1048576, "message too long");
        let mut msg = vec![0; n];
        socket.read_exact(&mut msg).await?;
        Ok(serde_json::from_slice(&msg)?)
    })
    .await?
}

#[derive(Clone)]
pub struct Client(PathBuf);

impl Client {
    pub fn new(home: impl AsRef<Path>) -> Self {
        Self(home.as_ref().join("mesh.sock"))
    }

    async fn request(&self, req: Request) -> Result<(UnixStream, Reply)> {
        let mut socket = UnixStream::connect(&self.0)
            .await
            .context("cannot connect to mesh daemon, run tetra-mesh up")?;
        write(&mut socket, &req).await?;
        match read(&mut socket).await? {
            Reply::Error(e) => bail!("{e}"),
            reply => Ok((socket, reply)),
        }
    }

    pub(crate) async fn info(&self) -> Result<Info> {
        timeout(Duration::from_secs(2), async {
            let (_, Reply::Info(info)) = self.request(Request::Info).await? else {
                bail!("expected daemon information")
            };
            Ok(info)
        })
        .await?
    }

    pub async fn devices(&self) -> Result<Vec<Device>> {
        let (_, Reply::List(devices)) = self.request(Request::List).await? else {
            bail!("expected device list")
        };
        Ok(devices)
    }

    pub async fn connect(&self, peer: &str, service: &str) -> Result<(Kind, UnixStream)> {
        let (stream, Reply::Ready(kind)) = self
            .request(Request::Open {
                peer: peer.into(),
                service: crate::sharing::canonical(service),
                upload: None,
            })
            .await?
        else {
            bail!("use open for Tetramote")
        };
        Ok((kind, stream))
    }

    pub async fn tetramote(&self, peer: &str) -> Result<url::Url> {
        let (_, Reply::Guest(link)) = self
            .request(Request::Open {
                peer: peer.into(),
                service: "tetramote".into(),
                upload: None,
            })
            .await?
        else {
            bail!("expected a Tetramote guest link")
        };
        crate::bridge::guest_url(&link)
    }

    pub async fn send(&self, peer: &str, path: impl AsRef<Path>) -> Result<()> {
        let path = path.as_ref();
        ensure!(path.symlink_metadata()?.is_file(), "send a regular file");
        let mut file = tokio::fs::File::open(path).await?;
        let size = file.metadata().await?.len();
        let upload = Upload {
            name: path
                .file_name()
                .and_then(|n| n.to_str())
                .context("use a UTF-8 filename")?
                .into(),
            size,
        };
        upload.check()?;
        let (mut socket, Reply::Ready(Kind::Files)) = self
            .request(Request::Open {
                peer: peer.into(),
                service: "files".into(),
                upload: Some(upload),
            })
            .await?
        else {
            bail!("receiver refused file")
        };
        ensure!(
            tokio::io::copy(&mut (&mut file).take(size), &mut socket).await? == size,
            "file changed during transfer"
        );
        socket.shutdown().await?;
        ensure!(
            matches!(read::<Reply>(&mut socket).await?, Reply::Saved),
            "receiver did not confirm delivery"
        );
        Ok(())
    }
}
