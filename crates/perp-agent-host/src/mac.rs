//! The clipboard of the Mac.
#![expect(unsafe_code)]

use crate::clipboard::{Board, Contents, Fetch};
use crate::files;
use crate::lock;
use objc2::rc::{Retained, autoreleasepool};
use objc2::runtime::ProtocolObject;
use objc2::{AnyThread, DefinedClass, define_class, msg_send, sel};
use objc2_app_kit::{
    NSBitmapImageFileType, NSBitmapImageRep, NSPasteboard, NSPasteboardAccessBehavior,
    NSPasteboardItem, NSPasteboardItemDataProvider, NSPasteboardType, NSPasteboardWriting,
};
use objc2_foundation::{
    NSArray, NSData, NSDictionary, NSObject, NSObjectProtocol, NSString, NSURL,
};
use perp_agent_proto::{Kind, Offer, Piece};
use std::io::{self, Cursor, Read};
use std::path::PathBuf;
use std::sync::{Arc, Mutex, OnceLock};

const TEXT: &str = "public.utf8-plain-text";
const HTML: &str = "public.html";
const RTF: &str = "public.rtf";
const PNG: &str = "public.png";
const TIFF: &str = "public.tiff";
const FILE: &str = "public.file-url";

/// With one of these, a password manager or the like says that nobody should keep the content.
const SECRET: [&str; 4] = [
    "org.nspasteboard.ConcealedType",
    "org.nspasteboard.TransientType",
    "com.agilebits.onepassword",
    "de.petermaurer.TransientPasteboardType",
];

/// The Mac's clipboard. Pasting something from the guest happens on the main thread, so that has
/// to run AppKit's event loop.
pub struct MacBoard {
    /// Another clipboard than the usual one, for tests.
    name: Option<String>,
    /// Where files from the guest go until the Mac's program has copied them.
    folder: PathBuf,
    /// AppKit does not promise that a clipboard may be used by several threads at a time.
    turn: Mutex<Option<files::Copied>>,
}

impl MacBoard {
    pub fn new(folder: PathBuf) -> Self {
        Self {
            name: None,
            folder,
            turn: Mutex::default(),
        }
    }

    /// One that has nothing to do with the user's.
    pub fn named(name: &str, folder: PathBuf) -> Self {
        Self {
            name: Some(name.into()),
            ..Self::new(folder)
        }
    }

    fn board(&self) -> Retained<NSPasteboard> {
        match &self.name {
            None => NSPasteboard::generalPasteboard(),
            Some(name) => NSPasteboard::pasteboardWithName(&NSString::from_str(name)),
        }
    }
}

/// What macOS does when we read the user's clipboard. Asking for this does not read it.
pub fn permission() -> &'static str {
    let board = NSPasteboard::generalPasteboard();
    // Older versions never ask.
    if !board.respondsToSelector(sel!(accessBehavior)) {
        return "allows it";
    }
    match board.accessBehavior() {
        NSPasteboardAccessBehavior::AlwaysAllow => "allows it",
        NSPasteboardAccessBehavior::AlwaysDeny => "refuses it",
        _ => "asks the user each time",
    }
}

fn types(board: &NSPasteboard) -> Vec<String> {
    let types = board.types();
    types
        .iter()
        .flat_map(|types| types.iter())
        .map(|name| name.to_string())
        .collect()
}

fn data(board: &NSPasteboard, name: &str) -> Option<Vec<u8>> {
    Some(board.dataForType(&NSString::from_str(name))?.to_vec())
}

fn text(data: Vec<u8>) -> String {
    let text = String::from_utf8_lossy(&data);
    text.replace("\r\n", "\n").replace('\r', "\n")
}

fn png(tiff: &[u8]) -> Option<Vec<u8>> {
    let image = NSBitmapImageRep::imageRepWithData(&NSData::with_bytes(tiff))?;
    // SAFETY: Without properties there is nothing that could have the wrong type.
    let png = unsafe {
        image.representationUsingType_properties(NSBitmapImageFileType::PNG, &NSDictionary::new())
    }?;
    Some(png.to_vec())
}

fn copied_files(board: &NSPasteboard) -> Vec<PathBuf> {
    let items = board.pasteboardItems();
    items
        .iter()
        .flat_map(|items| items.iter())
        .filter_map(|item| {
            let url = item.stringForType(&NSString::from_str(FILE))?;
            let url = NSURL::URLWithString(&url)?;
            // Finder says it with a number instead of a name.
            Some(url.filePathURL()?.path()?.to_string().into())
        })
        .collect()
}

impl Board for MacBoard {
    fn count(&self) -> u64 {
        let _turn = lock(&self.turn);
        autoreleasepool(|_| self.board().changeCount() as u64)
    }

    fn offer(&self) -> Offer {
        let _turn = lock(&self.turn);
        autoreleasepool(|_| {
            let board = self.board();
            let offer = board.changeCount() as u64;
            let types = types(&board);
            let has = |name: &str| types.iter().any(|known| known == name);
            let mut kinds = Vec::new();
            let mut files = 0;
            if SECRET.iter().any(|name| has(name)) {
                return Offer {
                    offer,
                    kinds,
                    files,
                };
            }
            if has(FILE) {
                // Finder adds names and icons, which nobody wants to paste.
                kinds.push(Kind::Files);
                files = board.pasteboardItems().map_or(0, |items| items.count()) as u32;
            } else {
                let known = [
                    (Kind::Text, has(TEXT)),
                    (Kind::Html, has(HTML)),
                    (Kind::Rtf, has(RTF)),
                    (Kind::Png, has(PNG) || has(TIFF)),
                ];
                kinds.extend(known.iter().filter(|(_, is_there)| *is_there).map(|k| k.0));
            }
            Offer {
                offer,
                kinds,
                files,
            }
        })
    }

    fn read(&self, piece: Piece) -> Option<Contents> {
        let mut turn = lock(&self.turn);
        autoreleasepool(|_| {
            let board = self.board();
            let is_same = || board.changeCount() as u64 == piece.offer;
            if !is_same() {
                return None;
            }
            let content = match piece.kind {
                Kind::Text => text(data(&board, TEXT)?).into_bytes(),
                Kind::Html => text(data(&board, HTML)?).into_bytes(),
                Kind::Rtf => data(&board, RTF)?,
                Kind::Png => match data(&board, PNG) {
                    Some(png) => png,
                    None => png(&data(&board, TIFF)?)?,
                },
                Kind::Files => {
                    if turn
                        .as_ref()
                        .is_none_or(|copied| copied.offer != piece.offer)
                    {
                        *turn = Some(files::Copied::new(piece.offer, &copied_files(&board)));
                    }
                    let copied = turn.as_ref()?;
                    if let Some(place) = piece.file {
                        return copied.open(place);
                    }
                    copied.list()
                }
                Kind::Unknown => return None,
            };
            // The user was quicker than us.
            if !is_same() || content.len() as u64 > piece.kind.most_bytes() {
                return None;
            }
            Some(Box::new(Cursor::new(content)) as Contents)
        })
    }

    fn put(&self, offer: Offer, fetch: Fetch) -> u64 {
        const MOST_FILES: u32 = 10_000;
        let _turn = lock(&self.turn);
        autoreleasepool(|_| {
            let mut items = Vec::new();
            let mut add = |names: &[&str], file: Option<u32>, staged: &Arc<OnceLock<_>>| {
                let provider = Provider::new(Promise {
                    offer: offer.offer,
                    file,
                    fetch: fetch.clone(),
                    folder: self.folder.clone(),
                    staged: staged.clone(),
                });
                let item = NSPasteboardItem::new();
                let names: Vec<_> = names.iter().map(|name| NSString::from_str(name)).collect();
                item.setDataProvider_forTypes(
                    ProtocolObject::from_ref(&*provider),
                    &NSArray::from_retained_slice(&names),
                );
                items.push(ProtocolObject::<dyn NSPasteboardWriting>::from_retained(
                    item,
                ));
            };
            let staged = Arc::default();
            if offer.kinds.contains(&Kind::Files) {
                for file in 0..offer.files.clamp(1, MOST_FILES) {
                    add(&[FILE], Some(file), &staged);
                }
            } else {
                let names: Vec<_> = offer.kinds.iter().filter_map(|&kind| name(kind)).collect();
                add(&names, None, &staged);
            }
            let board = self.board();
            let count = board.clearContents();
            if !board.writeObjects(&NSArray::from_retained_slice(&items)) {
                eprintln!("the Mac's clipboard does not take what the guest has");
            }
            count as u64
        })
    }
}

fn name(kind: Kind) -> Option<&'static str> {
    match kind {
        Kind::Text => Some(TEXT),
        Kind::Html => Some(HTML),
        Kind::Rtf => Some(RTF),
        Kind::Png => Some(PNG),
        Kind::Files | Kind::Unknown => None,
    }
}

/// Something that the guest still has to send.
struct Promise {
    offer: u64,
    /// Which of the copied files it is.
    file: Option<u32>,
    fetch: Fetch,
    folder: PathBuf,
    /// Where the copied files are, once somebody wants one of them.
    staged: Arc<OnceLock<Vec<PathBuf>>>,
}

impl Promise {
    fn keep(&self, name: &str) -> io::Result<Vec<u8>> {
        let kind = match name {
            TEXT => Kind::Text,
            HTML => Kind::Html,
            RTF => Kind::Rtf,
            PNG => Kind::Png,
            FILE => {
                let place = self.file.unwrap_or(0) as usize;
                let paths = match self.staged.get() {
                    Some(paths) => paths,
                    None => {
                        let paths = files::stage(&self.folder, self.offer, &*self.fetch)?;
                        self.staged.get_or_init(|| paths)
                    }
                };
                let path = paths
                    .get(place)
                    .ok_or_else(|| io::Error::other("the guest sent fewer files"))?;
                let path = NSString::from_str(&path.to_string_lossy());
                let url = NSURL::fileURLWithPath(&path).absoluteString();
                let url = url.ok_or_else(|| io::Error::other("the file has no address"))?;
                return Ok(url.to_string().into_bytes());
            }
            _ => return Err(io::Error::other("nobody offered that")),
        };
        let piece = Piece {
            offer: self.offer,
            kind,
            file: None,
        };
        let mut content = Vec::new();
        (self.fetch)(piece)?.read_to_end(&mut content)?;
        if matches!(kind, Kind::Text | Kind::Html) {
            content = text(content).into_bytes();
        }
        Ok(content)
    }
}

define_class!(
    // SAFETY: NSObject has no rules for its subclasses, and this one has no `Drop`.
    #[unsafe(super(NSObject))]
    #[name = "PerpClipboardProvider"]
    #[ivars = Promise]
    struct Provider;

    // SAFETY: It has no rules.
    unsafe impl NSObjectProtocol for Provider {}

    // SAFETY: The signature is the protocol's.
    unsafe impl NSPasteboardItemDataProvider for Provider {
        #[unsafe(method(pasteboard:item:provideDataForType:))]
        fn provide(
            &self,
            _: Option<&NSPasteboard>,
            item: &NSPasteboardItem,
            name: &NSPasteboardType,
        ) {
            match self.ivars().keep(&name.to_string()) {
                Ok(content) => {
                    item.setData_forType(&NSData::with_bytes(&content), name);
                }
                Err(error) => eprintln!("cannot paste what the guest has: {error}"),
            }
        }
    }
);

impl Provider {
    fn new(promise: Promise) -> Retained<Self> {
        let this = Self::alloc().set_ivars(promise);
        // SAFETY: This is the initializer of NSObject.
        unsafe { msg_send![super(this), init] }
    }
}
