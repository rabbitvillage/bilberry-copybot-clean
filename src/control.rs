//! Signals stop the next submission without cancelling an in-flight request.
use anyhow::{Result, bail};
use std::{
    path::Path,
    sync::atomic::{AtomicBool, Ordering},
};
static STOP_REQUESTED: AtomicBool = AtomicBool::new(false);
pub fn requested() -> bool {
    STOP_REQUESTED.load(Ordering::SeqCst)
}
pub fn check(path: &Path) -> Result<()> {
    if requested() {
        bail!("process stop requested")
    }
    match std::fs::symlink_metadata(path) {
        Ok(_) => bail!("STOP marker present"),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(()),
        Err(_) => bail!("cannot verify stop marker"),
    }
}
pub fn install() -> Result<()> {
    #[cfg(unix)]
    {
        use tokio::signal::unix::{SignalKind, signal};
        let mut interrupt = signal(SignalKind::interrupt())?;
        let mut terminate = signal(SignalKind::terminate())?;
        tokio::spawn(async move {
            tokio::select! {_=interrupt.recv()=>{},_=terminate.recv()=>{}};
            STOP_REQUESTED.store(true, Ordering::SeqCst);
        });
    }
    #[cfg(not(unix))]
    tokio::spawn(async {
        let _ = tokio::signal::ctrl_c().await;
        STOP_REQUESTED.store(true, Ordering::SeqCst);
    });
    Ok(())
}
