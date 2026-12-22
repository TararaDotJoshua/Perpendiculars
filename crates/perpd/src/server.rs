//! Answers front ends.

use crate::registry::Registry;
use perp_proto::api::{
    ApiError, Command, DaemonInfo, ErrorCode, IsoChange, Reply, Request, Response, VmInfo,
};
use perp_proto::framing::{self, FrameError, MAX_MESSAGE_BYTES};
use std::path::Path;
use std::sync::Arc;
use tokio::io::{AsyncBufReadExt, AsyncReadExt, AsyncWriteExt, BufReader};
use tokio::net::{UnixListener, UnixStream};
use tokio::sync::Notify;

/// Runs until a client sends [`Command::Shutdown`].
pub async fn serve(listener: UnixListener, registry: Arc<Registry>) {
    let shutdown = Arc::new(Notify::new());
    loop {
        tokio::select! {
            () = shutdown.notified() => return,
            connection = listener.accept() => match connection {
                Ok((stream, _)) => {
                    let (registry, shutdown) = (registry.clone(), shutdown.clone());
                    tokio::spawn(async move {
                        if let Err(error) = talk(stream, &registry, &shutdown).await {
                            eprintln!("client: {error}");
                        }
                    });
                }
                Err(error) => {
                    eprintln!("accept: {error}");
                    // Out of file descriptors, most likely. Do not spin.
                    tokio::time::sleep(std::time::Duration::from_millis(100)).await;
                }
            },
        }
    }
}

async fn talk(
    stream: UnixStream,
    registry: &Registry,
    shutdown: &Notify,
) -> Result<(), FrameError> {
    // The socket's folder is private already. This also holds if someone loosens it.
    if stream.peer_cred()?.uid() != rustix::process::geteuid().as_raw() {
        return Ok(());
    }
    let (reader, mut writer) = stream.into_split();
    let mut reader = BufReader::new(reader);
    loop {
        let mut line = Vec::new();
        (&mut reader)
            .take(MAX_MESSAGE_BYTES as u64 + 1)
            .read_until(b'\n', &mut line)
            .await?;
        let Some(message) = framing::decode_line(&line)? else {
            return Ok(());
        };

        let (response, stop) = match Request::parse(message) {
            Ok(request) => {
                let stop = request.command == Command::Shutdown;
                (answer(request.command, registry).await, stop)
            }
            Err(error) => (Err(error), false),
        };
        let response = response.map_or_else(Response::Error, Response::Ok);
        writer.write_all(&framing::encode(&response)).await?;
        if stop {
            shutdown.notify_one();
            return Ok(());
        }
    }
}

async fn answer(command: Command, registry: &Registry) -> Result<Reply, ApiError> {
    let one = |info: VmInfo| Reply::Vm(Box::new(info));
    Ok(match command {
        Command::Status => {
            let (vms, active_vms) = registry.active().await;
            Reply::Daemon(DaemonInfo {
                version: env!("CARGO_PKG_VERSION").into(),
                pid: std::process::id(),
                vms,
                active_vms,
            })
        }
        Command::Shutdown => Reply::Done,
        Command::Limits => Reply::Limits(registry.limits().await?),
        Command::List => Reply::Vms(registry.list().await),
        Command::Create { spec } => one(registry.create(spec).await?),
        Command::Info { vm } => one(registry.find(&vm).await?.info()),
        Command::Configure { vm, change } => {
            if let Some(IsoChange::Attach(path)) = &change.iso {
                require_file(path)?;
            }
            let vm = registry.find(&vm).await?;
            one(vm.configure(change, registry.limits().await?).await?)
        }
        Command::Delete { vm } => {
            registry.delete(&vm).await?;
            Reply::Done
        }
        Command::Install { vm, restore_image } => {
            require_file(&restore_image)?;
            one(registry.find(&vm).await?.install(restore_image).await?)
        }
        Command::Start { vm, headless } => one(registry.find(&vm).await?.start(headless).await?),
        Command::Stop { vm, how } => one(registry.find(&vm).await?.stop(how).await?),
        Command::Pause { vm } => one(registry.find(&vm).await?.pause().await?),
        Command::Resume { vm } => one(registry.find(&vm).await?.resume().await?),
        Command::ShowWindow { vm } => one(registry.find(&vm).await?.show_window().await?),
        Command::TakeSnapshot { vm, name } => {
            one(registry.find(&vm).await?.take_snapshot(name).await?)
        }
        Command::GoBack { vm, snapshot } => {
            one(registry.find(&vm).await?.go_back(snapshot).await?)
        }
        Command::DeleteSnapshot { vm, snapshot } => {
            one(registry.find(&vm).await?.delete_snapshot(snapshot).await?)
        }
    })
}

fn require_file(path: &Path) -> Result<(), ApiError> {
    if path.is_absolute() && path.is_file() {
        return Ok(());
    }
    Err(ApiError::new(
        ErrorCode::InvalidArgument,
        format!("{} is not the absolute path of a file", path.display()),
    ))
}
