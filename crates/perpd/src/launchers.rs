//! Keeps the apps for the guests' programs up to date. That can take seconds, so nobody waits.

use perp_config::apps::AppList;
use perp_config::{Bundle, VmConfig};
use perp_launcher::{Machine, Tools};
use perp_proto::Paths;
use std::io;
use std::sync::mpsc::{Sender, channel};
use uuid::Uuid;

/// Cheap to clone.
#[derive(Clone)]
pub struct Launchers(Sender<Job>);

enum Job {
    Update {
        id: Uuid,
        name: String,
        bundle: Bundle,
    },
    Remove(Uuid),
}

impl Launchers {
    pub fn new(paths: &Paths) -> io::Result<Self> {
        let daemon = std::env::current_exe()?;
        let tools = Tools {
            launcher: daemon.with_file_name("perp-launcher"),
            command: daemon.with_file_name("perp"),
            home: (!paths.is_usual()).then(|| paths.root().to_owned()),
            folder: paths.launchers(),
            announces: paths.is_usual(),
        };
        let (sender, jobs) = channel();
        std::thread::Builder::new()
            .name("launchers".into())
            .spawn(move || {
                for job in jobs {
                    if let Err(error) = work(&tools, &job) {
                        eprintln!("cannot make the apps for the programs: {error}");
                    }
                }
            })?;
        Ok(Self(sender))
    }

    /// Makes them what the settings and the list of the programs say.
    pub fn update(&self, config: &VmConfig, bundle: &Bundle) {
        self.send(if config.launchers {
            Job::Update {
                id: config.id,
                name: config.name.clone(),
                bundle: bundle.clone(),
            }
        } else {
            Job::Remove(config.id)
        });
    }

    pub fn remove(&self, machine: Uuid) {
        self.send(Job::Remove(machine));
    }

    fn send(&self, job: Job) {
        // The thread only ends with the daemon.
        let _ = self.0.send(job);
    }
}

fn work(tools: &Tools, job: &Job) -> io::Result<()> {
    match job {
        Job::Update { id, name, bundle } => {
            // Before the guest has said what it has, there is nothing to do.
            let Some(list) = AppList::load(bundle)? else {
                return Ok(());
            };
            let machine = Machine {
                id: *id,
                name,
                apps: &list.apps,
                icons: &bundle.apps(),
            };
            let made = perp_launcher::update(tools, machine)?;
            if made > 0 {
                eprintln!("{name}: made {made} apps");
            }
            Ok(())
        }
        Job::Remove(machine) => perp_launcher::remove(tools, *machine),
    }
}
