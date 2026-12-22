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
    setup_with(1 << 20)
}

fn setup_with(memory: usize) -> Setup {
    let memory = GuestMemoryMmap::from_ranges(&[(GuestAddress(START), memory)]).unwrap();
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
fn stores_pictures_in_the_guest() {
    const ROW: usize = 1024 * 4;
    const LEN: u32 = 640 * ROW as u32;
    const PIECES: [(u64, u32); 2] = [(START + 0x40_0000, 1001), (START + 0x50_0000, 0x28_0000)];
    let mut setup = setup_with(8 << 20);
    // Blue or red first, with and without opacity.
    for (id, format) in (1..).zip([1, 2, 67, 134]) {
        let picture = Texture {
            format,
            width: 1024,
            height: 640,
            flags: 0,
            ..PICTURE
        };
        let pixels: Vec<u8> = (0..LEN).map(|at| (at * 7 / 3 + format) as u8).collect();
        let memory = setup.memory.clone();
        let renderer = &mut setup.renderer;
        memory.write_slice(&pixels, GuestAddress(START)).unwrap();
        renderer.create_texture(id, &picture).unwrap();
        renderer
            .attach_backing(id, &backing(&[(START, LEN)]))
            .unwrap();
        let whole = Transfer {
            size: [1024, 640, 1],
            ..Transfer::default()
        };
        renderer.load(id, 0, &whole).unwrap();
        renderer.detach_backing(id);
        renderer.attach_backing(id, &backing(&PIECES)).unwrap();
        // We do the large one, and the renderer the small one. Both leave room between the rows.
        for (width, height) in [(1000, 600), (100, 90)] {
            for (address, len) in PIECES {
                let nothing = vec![0; len as usize];
                memory.write_slice(&nothing, GuestAddress(address)).unwrap();
            }
            let part = Transfer {
                start: [10, 20, 0],
                size: [width, height, 1],
                stride: ROW as u32,
                offset: 48,
                ..Transfer::default()
            };
            renderer.store(id, 0, &part).unwrap();
            let mut stored = Vec::new();
            for (address, len) in PIECES {
                let mut piece = vec![0; len as usize];
                memory
                    .read_slice(&mut piece, GuestAddress(address))
                    .unwrap();
                stored.append(&mut piece);
            }
            assert_eq!(stored[..48], [0; 48]);
            let len = width as usize * 4;
            for row in 0..height as usize {
                let wanted = &pixels[(20 + row) * ROW + 40..][..len];
                let (stored, room) = stored[48 + row * ROW..][..ROW].split_at(len);
                for (pixel, wanted) in stored.chunks(4).zip(wanted.chunks(4)) {
                    assert_eq!(pixel[..3], wanted[..3], "format {format}, row {row}");
                }
                assert!(room.iter().all(|&byte| byte == 0));
            }
            let far = Transfer {
                offset: 0x28_0000,
                ..part
            };
            assert_eq!(renderer.store(id, 0, &far), Err(Refused));
        }
    }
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
        if set.id == 7 {
            // Direct3D 12, and its newer shaders. Without both, Windows does not use it.
            let bits = u32::from_ne_bytes(data[4..8].try_into().unwrap());
            let library = std::env::var_os("VKD3D_VULKAN_LIBRARY").is_some();
            assert_eq!(bits & 0x41 == 0x41, library);
        }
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
