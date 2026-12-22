//! Draws with the real libraries. They are not part of this project, so without them the test
//! only says that it did nothing.

use perp_devices::gpu::{Backing, Blob, Finished, Refused, Renderer, Texture, Timeline, Transfer};
use perp_gpu::VirglRenderer;
use std::path::Path;
use std::process::Command;
use std::sync::Arc;
use std::sync::mpsc::{Receiver, channel};
use std::time::{Duration, Instant};
use vm_memory::{Bytes, GuestAddress, GuestMemoryMmap};

/// The libraries read the environment, which has to be complete before the program starts.
#[test]
fn draws() {
    let folder = Path::new(env!("CARGO_MANIFEST_DIR")).join("../../target/graphics");
    if !folder.join("virglrenderer.1.framework").is_dir() {
        eprintln!(
            "skipped: there are no graphics libraries in {}",
            folder.display()
        );
        return;
    }
    let status = Command::new(std::env::current_exe().unwrap())
        .args(["--ignored", "--nocapture", "--test-threads=1"])
        .envs(perp_gpu::environment(&folder))
        .status()
        .unwrap();
    assert!(status.success());
}

const START: u64 = 0x4000_0000;

struct Setup {
    memory: Arc<GuestMemoryMmap>,
    renderer: VirglRenderer,
    finished: Receiver<(Timeline, u32)>,
}

fn setup() -> Setup {
    let memory = GuestMemoryMmap::from_ranges(&[(GuestAddress(START), 1 << 20)]).unwrap();
    let memory = Arc::new(memory);
    let (tell, finished) = channel();
    let tell: Finished = Box::new(move |timeline, ticket| {
        let _ = tell.send((timeline, ticket));
    });
    let renderer = VirglRenderer::new(memory.clone(), None, tell).unwrap();
    Setup {
        memory,
        renderer,
        finished,
    }
}

impl Setup {
    fn wait(&mut self, wanted: (Timeline, u32)) {
        let start = Instant::now();
        while start.elapsed() < Duration::from_secs(10) {
            self.renderer.poll();
            if let Ok(finished) = self.finished.recv_timeout(Duration::from_millis(1)) {
                assert_eq!(finished, wanted);
                return;
            }
        }
        panic!("{wanted:?} did not finish");
    }
}

fn backing(pieces: &[(u64, u32)]) -> Backing {
    let entry = |&(address, len): &(u64, u32)| {
        let mut entry = [0; 16];
        entry[..8].copy_from_slice(&address.to_le_bytes());
        entry[8..12].copy_from_slice(&len.to_le_bytes());
        entry
    };
    Backing::new(&pieces.iter().map(entry).collect::<Vec<_>>())
}

const PICTURE: Texture = Texture {
    target: 2,
    format: 2, // blue, green, red, unused
    bind: 1 << 1,
    width: 4,
    height: 3,
    depth: 1,
    array_size: 1,
    last_level: 0,
    samples: 0,
    flags: 1,
};

#[test]
#[ignore = "started by `draws`"]
fn keeps_pictures_as_they_are() {
    let mut setup = setup();
    let pixels: Vec<u8> = (0..48).collect();
    // In two pieces, which are not in order.
    setup
        .memory
        .write_slice(&pixels[..20], GuestAddress(START + 0x2000))
        .unwrap();
    setup
        .memory
        .write_slice(&pixels[20..], GuestAddress(START + 0x1000))
        .unwrap();
    let renderer = &mut setup.renderer;
    renderer.create_texture(1, &PICTURE).unwrap();
    let list = backing(&[(START + 0x2000, 20), (START + 0x1000, 28)]);
    renderer.attach_backing(1, &list).unwrap();
    let whole = Transfer {
        size: [4, 3, 1],
        ..Transfer::default()
    };
    renderer.load(1, 0, &whole).unwrap();
    let mut read = vec![0; 48];
    renderer
        .read_texture(1, [0, 0], [4, 3], 16, &mut read)
        .unwrap();
    for (row, wanted) in read.chunks(4).zip(pixels.chunks(4)) {
        assert_eq!(row[..3], wanted[..3], "{read:?}");
    }
    let mut part = vec![0; 16];
    renderer
        .read_texture(1, [1, 1], [2, 2], 8, &mut part)
        .unwrap();
    let wanted = [&pixels[20..28], &pixels[36..44]].concat();
    for (pixel, wanted) in part.chunks(4).zip(wanted.chunks(4)) {
        assert_eq!(pixel[..3], wanted[..3], "{part:?}");
    }
    // Too small a place for it.
    let small = &mut read[..40];
    assert_eq!(
        renderer.read_texture(1, [0, 0], [4, 3], 16, small),
        Err(Refused)
    );
    assert_eq!(
        renderer.read_texture(1, [2, 0], [4, 3], 16, &mut read),
        Err(Refused)
    );

    renderer.finish(Timeline::Global, 1).unwrap();
    setup.wait((Timeline::Global, 1));
    setup.renderer.reset();
    assert_eq!(setup.renderer.load(1, 0, &whole), Err(Refused));
}

#[test]
#[ignore = "started by `draws`"]
fn refuses_places_outside_of_the_memory() {
    let mut setup = setup();
    let renderer = &mut setup.renderer;
    renderer.create_texture(1, &PICTURE).unwrap();
    for list in [
        &[(START - 1, 48)][..],
        &[(START, 16), (START + (1 << 20) - 1, 2)],
        &[(u64::MAX, 48)],
        &[(START, u32::MAX)],
    ] {
        assert_eq!(renderer.attach_backing(1, &backing(list)), Err(Refused));
        let blob = Blob {
            context: 0,
            memory: 1,
            flags: 1,
            id: 0,
            size: 48,
        };
        assert_eq!(renderer.create_blob(2, &blob, &backing(list)), Err(Refused));
    }
}

#[test]
#[ignore = "started by `draws`"]
fn runs_contexts_of_every_kind() {
    let mut setup = setup();
    let capsets = setup.renderer.capsets();
    let sets: Vec<_> = capsets.iter().map(|set| set.id).collect();
    assert_eq!(sets, [1, 2, 4, 7]);
    for (context, set) in (1..).zip(capsets) {
        let data = setup.renderer.capset(set.id, set.version).unwrap();
        assert_eq!(data.len(), set.size as usize);
        assert!(data.iter().any(|&byte| byte != 0));
        setup
            .renderer
            .create_context(context, set.id, b"test")
            .unwrap();
        // Nonsense must do no harm.
        let _ = setup.renderer.submit(context, &[0xff; 64]);
        assert_eq!(setup.renderer.submit(context, &[0; 7]), Err(Refused));
        let ring = Timeline::Ring { context, ring: 0 };
        if setup.renderer.finish(ring, context).is_ok() {
            setup.wait((ring, context));
        } else {
            eprintln!("context set {} takes no fences any more", set.id);
        }
        setup.renderer.destroy_context(context);
    }
    assert_eq!(setup.renderer.create_context(9, 77, b""), Err(Refused));
}

#[test]
#[ignore = "started by `draws`"]
fn shares_memory_of_the_render_server() {
    let mut setup = setup();
    for (context, set) in [(1, 4), (2, 7)] {
        setup
            .renderer
            .create_context(context, set, b"memory")
            .unwrap();
        let blob = Blob {
            context,
            memory: 2,
            flags: 1,
            id: 0,
            size: 0x5000,
        };
        setup
            .renderer
            .create_blob(context, &blob, &backing(&[]))
            .unwrap();
        let mut data = [1; 64];
        setup
            .renderer
            .read_blob(context, 0x4fc0, &mut data)
            .unwrap();
        assert_eq!(data, [0; 64]);
        assert_eq!(
            setup.renderer.read_blob(context, 1 << 40, &mut data),
            Err(Refused)
        );
        assert_eq!(
            setup.renderer.read_blob(context, u64::MAX, &mut data),
            Err(Refused)
        );
    }
}
