//! Compares the engine with pictures from real hardware.
//!
//! Runs the suites of <https://github.com/abaire/nxdk_pgraph_tests>, compiled
//! for the host by `build.sh`, and compares what they save with
//! <https://github.com/abaire/nxdk_pgraph_tests_golden_results>:
//!
//! ```text
//! golden LIBRARY RESOURCES RESULTS OUTPUT [--cpu] [--part I/N] [--test NAME] [SUITE...]
//! ```
//!
//! RESOURCES is the directory of that name in the tests, RESULTS the one in
//! the golden results. With `-` as LIBRARY it only compares what is in OUTPUT.
//! SUITE and NAME match parts of names. Pictures go to
//! OUTPUT, and one line per picture to standard output: how many pixels are
//! more than 2, 8 and 32 steps off in a color channel, how many in alpha.

use std::ffi::{CStr, CString, c_char, c_int, c_void};
use std::path::{Path, PathBuf};
use std::sync::OnceLock;

use kelvin::{Chip, Context, Dma, Engine, Memory, Order, Target};

const VRAM: usize = 64 << 20;

#[repr(C)]
struct Host {
    context: *mut c_void,
    vram: *mut u8,
    methods: extern "C" fn(*mut c_void, u32, u32, *const u32, usize),
    idle: extern "C" fn(*mut c_void),
    dma: extern "C" fn(*mut c_void, u32, u32, u32),
}

unsafe extern "C" {
    fn dlopen(path: *const c_char, mode: c_int) -> *mut c_void;
    fn dlsym(library: *mut c_void, name: *const c_char) -> *mut c_void;
    fn dlerror() -> *const c_char;
}

struct Card {
    engine: Engine,
    ctx: Context,
    mem: Ram,
}

struct Ram {
    vram: *mut u8,
    objects: Vec<Option<Dma>>,
}

impl Memory for Ram {
    fn vram(&mut self) -> &mut [u8] {
        unsafe { std::slice::from_raw_parts_mut(self.vram, VRAM) }
    }

    fn dma(&mut self, handle: u32) -> Option<Dma> {
        *self.objects.get(handle as usize)?
    }

    fn read(&mut self, _: &Dma, _: u32, _: &mut [u8]) {}

    fn write(&mut self, _: &Dma, _: u32, _: &[u8]) {}

    fn now(&mut self) -> u64 {
        0
    }
}

extern "C" fn methods(card: *mut c_void, method: u32, fixed: u32, data: *const u32, count: usize) {
    let card = unsafe { &mut *card.cast::<Card>() };
    let data = unsafe { std::slice::from_raw_parts(data, count) };
    let order = if fixed != 0 { Order::Fixed } else { Order::Increasing };
    card.engine.doorbell();
    let mut at = 0;
    while at < count {
        let from = if fixed != 0 { method } else { method + 4 * at as u32 };
        at += card.engine.run(&mut card.ctx, from, order, &data[at..], &mut card.mem).taken;
    }
    card.engine.poll(&mut card.mem);
    // Tests go on to use the memory without asking whether this is reached.
    if method == kelvin::methods::WAIT_FOR_IDLE {
        card.engine.sync(&mut card.mem);
    }
}

extern "C" fn idle(card: *mut c_void) {
    let card = unsafe { &mut *card.cast::<Card>() };
    card.engine.sync(&mut card.mem);
}

extern "C" fn dma(card: *mut c_void, handle: u32, base: u32, limit: u32) {
    let objects = unsafe { &mut (*card.cast::<Card>()).mem.objects };
    objects.resize(objects.len().max(handle as usize + 1), None);
    objects[handle as usize] = Some(Dma { handle, target: Target::Vram, base, limit });
}

static WANTED: OnceLock<(Vec<String>, usize, usize)> = OnceLock::new();

extern "C" fn wanted(_: *mut c_void, name: *const c_char) -> c_int {
    static NEXT: std::sync::atomic::AtomicUsize = std::sync::atomic::AtomicUsize::new(0);
    let name = unsafe { CStr::from_ptr(name) }.to_string_lossy().replace(' ', "_");
    let (suites, part, parts) = WANTED.get().unwrap();
    if !suites.is_empty() && !suites.iter().any(|s| name.contains(s.as_str())) {
        return 0;
    }
    let mine = NEXT.fetch_add(1, std::sync::atomic::Ordering::Relaxed) % parts == *part;
    if mine {
        eprintln!("{name}");
    }
    mine as c_int
}

fn picture(path: &Path) -> Option<(u32, u32, Vec<u8>)> {
    let mut decoder = png::Decoder::new(std::io::BufReader::new(std::fs::File::open(path).ok()?));
    decoder.set_transformations(png::Transformations::normalize_to_color8() | png::Transformations::ALPHA);
    let mut reader = decoder.read_info().ok()?;
    let mut pixels = vec![0; reader.output_buffer_size()?];
    let info = reader.next_frame(&mut pixels).ok()?;
    (info.color_type == png::ColorType::Rgba).then_some((info.width, info.height, pixels))
}

fn compare(ours: &Path, golden: &Path) -> String {
    let (Some((w, h, a)), Some((gw, gh, b))) = (picture(ours), picture(golden)) else { return "no golden picture".into() };
    if (w, h) != (gw, gh) {
        return format!("{w}x{h} instead of {gw}x{gh}");
    }
    let mut over = [0; 3];
    let mut alpha = 0;
    for (a, b) in a.as_chunks::<4>().0.iter().zip(b.as_chunks::<4>().0) {
        let off = (0..3).map(|i| a[i].abs_diff(b[i])).max().unwrap();
        for (n, limit) in over.iter_mut().zip([2, 8, 32]) {
            *n += (off > limit) as u32;
        }
        alpha += (a[3].abs_diff(b[3]) > 8) as u32;
    }
    format!("{:7} {:7} {:7} {alpha:7}", over[0], over[1], over[2])
}

fn main() {
    let mut args = std::env::args().skip(1);
    let mut next = || PathBuf::from(args.next().expect("LIBRARY RESOURCES RESULTS OUTPUT"));
    let (library, resources, results, output) = (next(), next(), next(), next());
    let (mut metal, mut part, mut test, mut suites) = (true, (0, 1), None, Vec::new());
    while let Some(arg) = args.next() {
        match arg.as_str() {
            "--cpu" => metal = false,
            "--part" => {
                let p = args.next().unwrap();
                let (i, n) = p.split_once('/').unwrap();
                part = (i.parse().unwrap(), n.parse().unwrap());
            }
            "--test" => test = Some(CString::new(args.next().unwrap()).unwrap()),
            _ => suites.push(arg),
        }
    }
    std::fs::create_dir_all(&output).unwrap();
    if library.as_os_str() != "-" {
        WANTED.set((suites, part.0, part.1)).unwrap();
        run(&library, &resources, &output, metal, test);
    }

    let list = |dir: &Path| {
        let mut all: Vec<_> = std::fs::read_dir(dir).into_iter().flatten().map(|e| e.unwrap().path()).collect();
        all.sort();
        all
    };
    for suite in list(&output) {
        for ours in list(&suite) {
            let name = ours.strip_prefix(&output).unwrap();
            println!("{} {}", compare(&ours, &results.join(name)), name.display());
        }
    }
}

fn run(library: &Path, resources: &Path, output: &Path, metal: bool, test: Option<CString>) {
    // The tests cut addresses to their low 26 bits.
    let layout = std::alloc::Layout::from_size_align(VRAM, VRAM).unwrap();
    let vram = unsafe { std::alloc::alloc_zeroed(layout) };
    let mut card = Box::new(Card {
        engine: Engine::new(Chip::Nv2a),
        ctx: Context::default(),
        mem: Ram { vram, objects: Vec::new() },
    });
    if metal {
        assert!(unsafe { card.engine.start_metal(std::slice::from_raw_parts_mut(vram, VRAM)) });
    }
    let card = Box::into_raw(card);

    let c = |p: &Path| CString::new(p.to_str().unwrap()).unwrap();
    unsafe {
        let library = dlopen(c(library).as_ptr(), 2);
        assert!(!library.is_null(), "{:?}", CStr::from_ptr(dlerror()));
        let start: extern "C" fn(*const Host, *const c_char, *const c_char) -> c_int =
            std::mem::transmute(dlsym(library, c"golden_start".as_ptr()));
        let run: extern "C" fn(extern "C" fn(*mut c_void, *const c_char) -> c_int, *const c_char) =
            std::mem::transmute(dlsym(library, c"golden_run".as_ptr()));
        let host = Host { context: card.cast(), vram, methods, idle, dma };
        start(&host, c(resources).as_ptr(), c(output).as_ptr());
        run(wanted, test.as_ref().map_or(std::ptr::null(), |t| t.as_ptr()));
        idle(card.cast());
        eprintln!("{:?}", (*card).engine.stats());
    }
}
