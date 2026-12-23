//! The input method (Text Services Framework). Each window is a document to it: the text before the caret of what is typed
//! into (`App::ime_text`) and, after it, what is being composed. An input method that reads the text before the caret can
//! take it back too: what it does to the document reaches the terminal as Backspaces and text ([`ImeEdit`]).

use std::cell::{Cell, RefCell};
use std::collections::{HashMap, VecDeque};

use windows::Win32::{
    Foundation::{E_FAIL, E_INVALIDARG, E_NOTIMPL, E_UNEXPECTED, HWND, POINT, RECT, S_OK},
    System::Com::{CLSCTX_INPROC_SERVER, COINIT_APARTMENTTHREADED, CoCreateInstance, CoInitializeEx, FORMATETC, IDataObject},
    UI::{Input::KeyboardAndMouse::GetFocus, TextServices::*},
};
use windows::core::{BOOL, ComObject, GUID, HRESULT, IUnknown, Interface, PCWSTR, PWSTR, Ref, Result, implement};

use crate::{app::ImeTarget, win};

/// What the input method did to the text before the caret.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum ImeEdit {
    /// Characters before the caret go.
    Erase(usize),
    Commit(String),
    /// What is being composed now; empty when nothing is.
    Preedit(String),
}

struct Documents {
    threads: ITfThreadMgrEx,
    client: u32,
    windows: HashMap<isize, Document>,
}

#[derive(Clone)]
struct Document {
    manager: ITfDocumentMgr,
    context: ITfContext,
    store: ComObject<Store>,
}

/// The one view of a document.
const VIEW: u32 = 1;

thread_local! {
    static DOCUMENTS: RefCell<Option<Documents>> = const { RefCell::new(None) };
}

/// Turns the framework on for the thread of the windows. Where that fails the system composes in a window of its own and the
/// text comes as WM_CHAR.
pub fn start() {
    // SAFETY: plain COM calls; the thread keeps COM to its end.
    let started = unsafe {
        let _ = CoInitializeEx(None, COINIT_APARTMENTTHREADED);
        CoCreateInstance(&CLSID_TF_ThreadMgr, None, CLSCTX_INPROC_SERVER).and_then(|threads: ITfThreadMgrEx| {
            let mut client = 0;
            threads.ActivateEx(&mut client, TF_TMAE_NOACTIVATETIP)?;
            Ok(Documents { threads, client, windows: HashMap::new() })
        })
    };
    match started {
        Ok(documents) => DOCUMENTS.set(Some(documents)),
        Err(e) => crate::util::log(&format!("input method: {e}")),
    }
}

pub fn stop() {
    if let Some(documents) = DOCUMENTS.take() {
        // SAFETY: activated in `start` on this thread.
        unsafe { let _ = documents.threads.Deactivate(); }
    }
}

/// Gives the window its document, which has the input method whenever the window has the keyboard.
pub fn attach(hwnd: HWND) {
    let Some((threads, client)) = DOCUMENTS.with_borrow(|documents| documents.as_ref().map(|d| (d.threads.clone(), d.client))) else { return };
    let made = Document::new(&threads, client, hwnd).and_then(|document| {
        // SAFETY: a window of this thread. The call gives back the document the window had, and none is no error.
        match unsafe { threads.AssociateFocus(hwnd, &document.manager) } {
            Err(e) if e.code().is_err() => Err(e),
            _ => Ok(document),
        }
    });
    match made {
        Ok(document) => DOCUMENTS.with_borrow_mut(|documents| {
            if let Some(documents) = documents { documents.windows.insert(hwnd.0 as isize, document); }
        }),
        Err(e) => crate::util::log(&format!("input method of a window: {e}")),
    }
}

/// The window is being destroyed.
pub fn detach(hwnd: HWND) {
    let gone = DOCUMENTS.with_borrow_mut(|documents| {
        let documents = documents.as_mut()?;
        Some((documents.threads.clone(), documents.windows.remove(&(hwnd.0 as isize))?))
    });
    if let Some((threads, document)) = gone {
        // SAFETY: as in `attach`.
        unsafe {
            let _ = threads.AssociateFocus(hwnd, None::<&ITfDocumentMgr>);
            let _ = document.manager.Pop(TF_POPF_ALL);
        }
    }
}

/// Tells the input method what changed in the window with the keyboard. Called from the message loop, with no window
/// borrowed: it answers with calls of its own. `painted` when a frame was drawn, which is when the caret is where it shows.
pub fn sync(painted: bool) {
    // SAFETY: a plain query.
    let focus = unsafe { GetFocus() }.0 as isize;
    let document = DOCUMENTS.with_borrow(|documents| documents.as_ref()?.windows.get(&focus).cloned());
    if let Some(document) = document {
        document.store.sync(&document.context, painted);
    }
}

impl Document {
    fn new(threads: &ITfThreadMgr, client: u32, hwnd: HWND) -> Result<Document> {
        let store = ComObject::new(Store { hwnd, ..Default::default() });
        // SAFETY: the out pointers live through the call.
        unsafe {
            let manager = threads.CreateDocumentMgr()?;
            let (mut context, mut cookie) = (None, 0);
            manager.CreateContext(client, 0, &store.to_interface::<IUnknown>(), &mut context, &mut cookie)?;
            let context = context.ok_or(E_FAIL)?;
            manager.Push(&context)?;
            Ok(Document { manager, context, store })
        }
    }
}

#[derive(Default)]
struct Text {
    target: ImeTarget,
    /// What the target said its text is when it was last asked.
    seen: String,
    /// The document: the text before the caret and the composition.
    text: Vec<u16>,
    /// What of it the target has, or was sent.
    sent: Vec<u16>,
    selection: (i32, i32),
    /// The selected character may still be rewritten, though it is no composition (Korean input methods).
    interim: bool,
    preedit: String,
    /// What the target was not told yet.
    edits: Vec<ImeEdit>,
}

#[implement(ITextStoreACP, ITfContextOwnerCompositionSink)]
#[derive(Default)]
struct Store {
    hwnd: HWND,
    text: RefCell<Text>,
    sink: RefCell<Option<ITextStoreACPSink>>,
    composition: RefCell<Option<ITfCompositionView>>,
    /// The lock that is held now (`TS_LF_*`), and those asked for meanwhile.
    lock: Cell<u32>,
    waiting: RefCell<VecDeque<u32>>,
    /// Where the caret was when the input method was last told.
    caret: Cell<Option<RECT>>,
}

/// How much of `a` and `b` is the same from the start, in whole characters.
fn common(a: &[u16], b: &[u16]) -> usize {
    let same = a.iter().zip(b).take_while(|(a, b)| a == b).count();
    same - usize::from(same > 0 && (0xD800..0xDC00).contains(&a[same - 1]))
}

impl Text {
    fn replace(&mut self, start: i32, end: i32, new: &[u16]) -> Result<TS_TEXTCHANGE> {
        if start < 0 || start > end || end as usize > self.text.len() {
            return Err(TS_E_INVALIDPOS.into());
        }
        self.text.splice(start as usize..end as usize, new.iter().copied());
        let new_end = start + new.len() as i32;
        self.selection = (new_end, new_end);
        Ok(TS_TEXTCHANGE { acpStart: start, acpOldEnd: end, acpNewEnd: new_end })
    }

    /// The edits that bring the target from what it has to the document, whose characters in `composing` are not final.
    fn settle(&mut self, composing: Option<(usize, usize)>) {
        let (start, end) = composing.unwrap_or((self.text.len(), self.text.len()));
        let preedit = String::from_utf16_lossy(&self.text[start..end]);
        let same = common(&self.text[..start], &self.sent);
        let gone = String::from_utf16_lossy(&self.sent[same..]).chars().count();
        if gone > 0 {
            self.edits.push(ImeEdit::Erase(gone));
        }
        if start > same {
            self.edits.push(ImeEdit::Commit(String::from_utf16_lossy(&self.text[same..start])));
        }
        if preedit != self.preedit {
            self.edits.push(ImeEdit::Preedit(preedit.clone()));
            self.preedit = preedit;
        }
        self.sent = self.text[..start].to_vec();
    }
}

impl Store {
    /// The characters that are not final, from the first to the one after the last.
    fn composing(&self) -> Option<(usize, usize)> {
        let view = self.composition.borrow().clone();
        let text = self.text.borrow();
        let (start, end) = match view {
            Some(view) => {
                let (mut start, mut length) = (0, 0);
                // SAFETY: the out pointers live through the call.
                unsafe { view.GetRange().ok()?.cast::<ITfRangeACP>().ok()?.GetExtent(&mut start, &mut length).ok()? };
                (start, start + length)
            }
            None if text.interim => text.selection,
            None => return None,
        };
        let end = (end.max(0) as usize).min(text.text.len());
        Some(((start.max(0) as usize).min(end), end))
    }

    /// Sends the target what the input method did since the last time.
    fn flush(&self) {
        let composing = self.composing();
        self.text.borrow_mut().settle(composing);
        self.deliver();
    }

    /// The edits wait while the window is busy (a message sent from inside one of its calls); `sync` tries them again.
    fn deliver(&self) {
        if self.text.borrow().edits.is_empty() {
            return;
        }
        win::with_app(self.hwnd, |app| {
            let (target, edits) = {
                let mut text = self.text.borrow_mut();
                (text.target, std::mem::take(&mut text.edits))
            };
            app.ime_edits(target, edits);
        });
    }

    fn sync(&self, context: &ITfContext, painted: bool) {
        self.deliver();
        if self.lock.get() != 0 {
            return;
        }
        let Some((target, now)) = win::with_app(self.hwnd, |app| (app.ime_target(), app.ime_text())) else { return };
        // Another pane or field has the keyboard: what was being composed stays in the one it was typed into.
        if self.composing().is_some() && target != self.text.borrow().target {
            self.text.borrow_mut().interim = false;
            if self.composition.borrow().is_some()
                && let Ok(owner) = context.cast::<ITfContextOwnerCompositionServices>()
            {
                // SAFETY: outside any lock of the document.
                unsafe { let _ = owner.TerminateComposition(None); }
            }
            self.flush();
        }
        let sink = self.sink.borrow().clone();
        // While something is composed the document is the input method's.
        if self.composing().is_none() && let Some(change) = self.take_over(target, now)
            && let Some(sink) = &sink
        {
            // SAFETY: outside any lock of the document.
            unsafe {
                let _ = sink.OnTextChange(TEXT_STORE_TEXT_CHANGE_FLAGS(0), &change);
                let _ = sink.OnSelectionChange();
            }
        }
        if painted {
            let end = self.text.borrow().text.len();
            let caret = self.extent(end, end);
            if self.caret.replace(caret) != caret && let Some(sink) = &sink {
                // SAFETY: as above.
                unsafe { let _ = sink.OnLayoutChange(TS_LC_CHANGE, VIEW); }
            }
        }
    }

    /// Makes the text of the target the document; what changed in it, if anything did. What was sent to the target counts as
    /// its text until that changes: the echo of a program takes a while.
    fn take_over(&self, target: ImeTarget, now: String) -> Option<TS_TEXTCHANGE> {
        let mut text = self.text.borrow_mut();
        if text.target == target && text.seen == now {
            return None;
        }
        let new: Vec<u16> = now.encode_utf16().collect();
        (text.target, text.seen) = (target, now);
        let start = common(&text.text, &new);
        let change = TS_TEXTCHANGE { acpStart: start as i32, acpOldEnd: text.text.len() as i32, acpNewEnd: new.len() as i32 };
        let changed = text.text != new;
        text.selection = (new.len() as i32, new.len() as i32);
        text.sent = new.clone();
        text.text = new;
        changed.then_some(change)
    }

    /// Where the characters from `start` to `end` are on the screen. The caret of the target is after what it was sent.
    fn extent(&self, start: usize, end: usize) -> Option<RECT> {
        let text = self.text.borrow();
        let same = common(&text.text, &text.sent);
        let between = |from: &[u16], app: &mut crate::app::App| app.ime_width(&String::from_utf16_lossy(from));
        let (left, right, top, height) = win::with_app(self.hwnd, |app| {
            let (x, y, height) = app.ime_origin()?;
            let mut at = |position: usize| {
                if position < same { x - between(&text.sent[position..], app) } else { x - between(&text.sent[same..], app) + between(&text.text[same..position], app) }
            };
            Some((at(start), at(end), y, height))
        })??;
        let (x, y) = win::client_to_screen(self.hwnd, (left, top));
        Some(RECT { left: x, top: y, right: x + right - left, bottom: y + height })
    }

    fn locked(&self, lock: TEXT_STORE_LOCK_FLAGS) -> Result<()> {
        if self.lock.get() & lock.0 == lock.0 { Ok(()) } else { Err(TS_E_NOLOCK.into()) }
    }

    fn grant(&self, sink: &ITextStoreACPSink, lock: u32) -> HRESULT {
        self.lock.set(lock);
        // SAFETY: the sink the framework gave; it works on the document inside the call.
        let granted = unsafe { sink.OnLockGranted(TEXT_STORE_LOCK_FLAGS(lock)) };
        self.lock.set(0);
        granted.map_or_else(|e| e.code(), |()| S_OK)
    }
}

impl ITfContextOwnerCompositionSink_Impl for Store_Impl {
    fn OnStartComposition(&self, view: Ref<ITfCompositionView>) -> Result<BOOL> {
        *self.composition.borrow_mut() = view.cloned();
        Ok(true.into())
    }

    fn OnUpdateComposition(&self, _: Ref<ITfCompositionView>, _: Ref<ITfRange>) -> Result<()> {
        Ok(())
    }

    fn OnEndComposition(&self, _: Ref<ITfCompositionView>) -> Result<()> {
        *self.composition.borrow_mut() = None;
        Ok(())
    }
}

// SAFETY of the raw pointers below: the framework passes the out parameters and the buffers of the interface, valid for the
// call; those that may be null are checked.
impl ITextStoreACP_Impl for Store_Impl {
    fn AdviseSink(&self, _: *const GUID, sink: Ref<IUnknown>, _: u32) -> Result<()> {
        *self.sink.borrow_mut() = Some(sink.ok()?.cast()?);
        Ok(())
    }

    fn UnadviseSink(&self, _: Ref<IUnknown>) -> Result<()> {
        *self.sink.borrow_mut() = None;
        Ok(())
    }

    fn RequestLock(&self, flags: u32) -> Result<HRESULT> {
        let sink = self.sink.borrow().clone().ok_or(E_UNEXPECTED)?;
        let wanted = flags & TS_LF_READWRITE.0;
        if self.lock.get() != 0 {
            if flags & TS_LF_SYNC != 0 {
                return Ok(TS_E_SYNCHRONOUS);
            }
            self.waiting.borrow_mut().push_back(wanted);
            return Ok(TS_S_ASYNC);
        }
        let granted = self.grant(&sink, wanted);
        loop {
            let Some(next) = self.waiting.borrow_mut().pop_front() else { break };
            let _ = self.grant(&sink, next);
        }
        self.flush();
        Ok(granted)
    }

    /// Transitory: what was typed is the terminal's and cannot be gone back to later.
    fn GetStatus(&self) -> Result<TS_STATUS> {
        Ok(TS_STATUS { dwDynamicFlags: 0, dwStaticFlags: TS_SS_TRANSITORY | TS_SS_NOHIDDENTEXT })
    }

    fn QueryInsert(&self, start: i32, end: i32, _: u32, new_start: *mut i32, new_end: *mut i32) -> Result<()> {
        if start < 0 || start > end || end as usize > self.text.borrow().text.len() {
            return Err(E_INVALIDARG.into());
        }
        unsafe { (*new_start, *new_end) = (start, end) };
        Ok(())
    }

    fn GetSelection(&self, index: u32, count: u32, selection: *mut TS_SELECTION_ACP, fetched: *mut u32) -> Result<()> {
        self.locked(TS_LF_READ)?;
        let one = count > 0 && matches!(index, 0 | TF_DEFAULT_SELECTION);
        unsafe {
            *fetched = u32::from(one);
            if one {
                let text = self.text.borrow();
                let (start, end) = text.selection;
                *selection = TS_SELECTION_ACP { acpStart: start, acpEnd: end, style: TS_SELECTIONSTYLE { ase: TS_AE_END, fInterimChar: text.interim.into() } };
            }
        }
        Ok(())
    }

    fn SetSelection(&self, count: u32, selection: *const TS_SELECTION_ACP) -> Result<()> {
        self.locked(TS_LF_READWRITE)?;
        if count == 0 {
            return Ok(());
        }
        let selection = unsafe { &*selection };
        let mut text = self.text.borrow_mut();
        if selection.acpStart < 0 || selection.acpStart > selection.acpEnd || selection.acpEnd as usize > text.text.len() {
            return Err(TS_E_INVALIDPOS.into());
        }
        text.selection = (selection.acpStart, selection.acpEnd);
        text.interim = selection.style.fInterimChar.as_bool();
        Ok(())
    }

    fn GetText(&self, start: i32, end: i32, plain: PWSTR, room: u32, length: *mut u32, runs: *mut TS_RUNINFO, runs_room: u32, runs_length: *mut u32, next: *mut i32) -> Result<()> {
        self.locked(TS_LF_READ)?;
        let text = self.text.borrow();
        let end = if end < 0 { text.text.len() } else { end as usize };
        let Some(wanted) = usize::try_from(start).ok().and_then(|start| text.text.get(start..end)) else { return Err(TS_E_INVALIDPOS.into()) };
        // With no room for the text only the runs are asked for.
        let given = if room == 0 { wanted.len() } else { wanted.len().min(room as usize) };
        unsafe {
            if room > 0 {
                std::ptr::copy_nonoverlapping(wanted.as_ptr(), plain.0, given);
            }
            *length = if room > 0 { given as u32 } else { 0 };
            let run = runs_room > 0 && given > 0;
            if run {
                *runs = TS_RUNINFO { uCount: given as u32, r#type: TS_RT_PLAIN };
            }
            *runs_length = u32::from(run);
            *next = start + given as i32;
        }
        Ok(())
    }

    fn SetText(&self, _: u32, start: i32, end: i32, new: &PCWSTR, length: u32) -> Result<TS_TEXTCHANGE> {
        self.locked(TS_LF_READWRITE)?;
        self.text.borrow_mut().replace(start, end, unsafe { units(new, length) })
    }

    fn InsertTextAtSelection(&self, flags: u32, new: &PCWSTR, length: u32, start: *mut i32, end: *mut i32, change: *mut TS_TEXTCHANGE) -> Result<()> {
        let query = flags & TS_IAS_QUERYONLY != 0;
        self.locked(if query { TS_LF_READ } else { TS_LF_READWRITE })?;
        let mut text = self.text.borrow_mut();
        let mut placed = text.selection;
        unsafe {
            if !query {
                let made = text.replace(placed.0, placed.1, units(new, length))?;
                placed = (made.acpStart, made.acpNewEnd);
                if !change.is_null() { *change = made; }
            }
            if !start.is_null() { *start = placed.0; }
            if !end.is_null() { *end = placed.1; }
        }
        Ok(())
    }

    fn GetEndACP(&self) -> Result<i32> {
        self.locked(TS_LF_READ)?;
        Ok(self.text.borrow().text.len() as i32)
    }

    fn GetActiveView(&self) -> Result<u32> {
        Ok(VIEW)
    }

    fn GetTextExt(&self, _: u32, start: i32, end: i32, rect: *mut RECT, clipped: *mut BOOL) -> Result<()> {
        self.locked(TS_LF_READ)?;
        if start < 0 || start > end || end as usize > self.text.borrow().text.len() {
            return Err(TS_E_INVALIDPOS.into());
        }
        let Some(at) = self.extent(start as usize, end as usize) else {
            // The frame that lays the text out tells the input method.
            self.caret.set(None);
            return Err(TS_E_NOLAYOUT.into());
        };
        unsafe { (*rect, *clipped) = (at, false.into()) };
        Ok(())
    }

    fn GetScreenExt(&self, _: u32) -> Result<RECT> {
        let (x, y) = win::client_to_screen(self.hwnd, (0, 0));
        let (width, height) = win::client_size(self.hwnd);
        Ok(RECT { left: x, top: y, right: x + width as i32, bottom: y + height as i32 })
    }

    fn GetWnd(&self, _: u32) -> Result<HWND> {
        Ok(self.hwnd)
    }

    fn GetACPFromPoint(&self, _: u32, _: *const POINT, _: u32) -> Result<i32> {
        Err(E_NOTIMPL.into())
    }

    fn GetFormattedText(&self, _: i32, _: i32) -> Result<IDataObject> {
        Err(E_NOTIMPL.into())
    }

    fn GetEmbedded(&self, _: i32, _: *const GUID, _: *const GUID) -> Result<IUnknown> {
        Err(E_NOTIMPL.into())
    }

    fn QueryInsertEmbedded(&self, _: *const GUID, _: *const FORMATETC) -> Result<BOOL> {
        Ok(false.into())
    }

    fn InsertEmbedded(&self, _: u32, _: i32, _: i32, _: Ref<IDataObject>) -> Result<TS_TEXTCHANGE> {
        Err(E_NOTIMPL.into())
    }

    fn InsertEmbeddedAtSelection(&self, _: u32, _: Ref<IDataObject>, _: *mut i32, _: *mut i32, _: *mut TS_TEXTCHANGE) -> Result<()> {
        Err(E_NOTIMPL.into())
    }

    // The document has no attributes.
    fn RequestSupportedAttrs(&self, _: u32, _: u32, _: *const GUID) -> Result<()> {
        Ok(())
    }

    fn RequestAttrsAtPosition(&self, _: i32, _: u32, _: *const GUID, _: u32) -> Result<()> {
        Ok(())
    }

    fn RequestAttrsTransitioningAtPosition(&self, _: i32, _: u32, _: *const GUID, _: u32) -> Result<()> {
        Ok(())
    }

    fn FindNextAttrTransition(&self, _: i32, _: i32, _: u32, _: *const GUID, _: u32, next: *mut i32, found: *mut BOOL, offset: *mut i32) -> Result<()> {
        unsafe { (*next, *found, *offset) = (0, false.into(), 0) };
        Ok(())
    }

    fn RetrieveRequestedAttrs(&self, _: u32, _: *mut TS_ATTRVAL, fetched: *mut u32) -> Result<()> {
        unsafe { *fetched = 0 };
        Ok(())
    }
}

/// # Safety
/// `text` points to `length` units, or is anything when there are none.
unsafe fn units<'a>(text: &PCWSTR, length: u32) -> &'a [u16] {
    if length == 0 || text.is_null() { &[] } else { unsafe { std::slice::from_raw_parts(text.0, length as usize) } }
}

/// The framework on a document with no window and no input method: the test makes the calls an input method makes, and reads
/// the edits, which wait for a window that is not there.
#[cfg(test)]
mod tests {
    use super::*;
    use std::rc::Rc;

    #[implement(ITfEditSession)]
    struct Session(Box<dyn Fn(u32) -> Result<()>>);

    impl ITfEditSession_Impl for Session_Impl {
        fn DoEditSession(&self, cookie: u32) -> Result<()> {
            (self.0)(cookie)
        }
    }

    #[implement(ITfCompositionSink)]
    struct Ended;

    impl ITfCompositionSink_Impl for Ended_Impl {
        fn OnCompositionTerminated(&self, _: u32, _: Ref<ITfComposition>) -> Result<()> {
            Ok(())
        }
    }

    struct Method {
        documents: Documents,
        document: Document,
        composition: Rc<RefCell<Option<ITfComposition>>>,
    }

    impl Method {
        fn before(text: &str) -> Method {
            start();
            let documents = DOCUMENTS.take().expect("the framework is there");
            let document = Document::new(&documents.threads, documents.client, HWND::default()).unwrap();
            document.store.take_over(ImeTarget::Popup, text.to_owned());
            Method { documents, document, composition: Rc::default() }
        }

        /// Runs `edit` as an input method does, and gives what the target is told after it.
        fn edit(&self, edit: impl Fn(&ITfContext, u32) -> Result<()> + 'static) -> Vec<ImeEdit> {
            let context = self.document.context.clone();
            let session: ITfEditSession = Session(Box::new(move |cookie| edit(&context, cookie))).into();
            unsafe { self.document.context.RequestEditSession(self.documents.client, &session, TF_ES_READWRITE | TF_ES_SYNC).unwrap().ok().unwrap() };
            std::mem::take(&mut self.document.store.text.borrow_mut().edits)
        }

        /// Composes `text` in the place of the `over` characters before the caret, or goes on with the composition.
        fn compose(&self, over: i32, text: &'static str) -> Vec<ImeEdit> {
            let held = self.composition.clone();
            self.edit(move |context, cookie| unsafe {
                if held.borrow().is_none() {
                    let range = context.cast::<ITfInsertAtSelection>()?.InsertTextAtSelection(cookie, TF_IAS_QUERYONLY, &[])?;
                    range.ShiftStart(cookie, -over, &mut 0, std::ptr::null())?;
                    let made = context.cast::<ITfContextComposition>()?.StartComposition(cookie, &range, &ITfCompositionSink::from(Ended))?;
                    *held.borrow_mut() = Some(made);
                }
                let range = held.borrow().as_ref().unwrap().GetRange()?;
                range.SetText(cookie, 0, &text.encode_utf16().collect::<Vec<_>>())
            })
        }

        fn end(&self) -> Vec<ImeEdit> {
            let held = self.composition.clone();
            self.edit(move |_, cookie| unsafe { held.take().unwrap().EndComposition(cookie) })
        }

        fn text_before(&self) -> String {
            let read = Rc::new(RefCell::new(String::new()));
            let to = read.clone();
            self.edit(move |context, cookie| unsafe {
                let mut selection = [TF_SELECTION::default()];
                context.GetSelection(cookie, TF_DEFAULT_SELECTION, &mut selection, &mut 0)?;
                let range = std::mem::ManuallyDrop::into_inner(std::mem::take(&mut selection[0].range)).unwrap();
                range.ShiftStart(cookie, -64, &mut 0, std::ptr::null())?;
                let (mut buffer, mut length) = ([0; 64], 0);
                range.GetText(cookie, 0, &mut buffer, &mut length)?;
                *to.borrow_mut() = String::from_utf16_lossy(&buffer[..length as usize]);
                Ok(())
            });
            read.take()
        }
    }

    impl Drop for Method {
        fn drop(&mut self) {
            unsafe {
                let _ = self.document.manager.Pop(TF_POPF_ALL);
                let _ = self.documents.threads.Deactivate();
            }
        }
    }

    fn erase(n: usize) -> ImeEdit { ImeEdit::Erase(n) }
    fn commit(text: &str) -> ImeEdit { ImeEdit::Commit(text.into()) }
    fn preedit(text: &str) -> ImeEdit { ImeEdit::Preedit(text.into()) }

    #[test]
    fn a_composition_shows_and_is_sent_when_it_ends() {
        let method = Method::before("$ ");
        assert_eq!(method.compose(0, "ㄨㄛ"), [preedit("ㄨㄛ")]);
        assert_eq!(method.compose(0, "我"), [preedit("我")]);
        assert_eq!(method.end(), [commit("我"), preedit("")]);
        assert_eq!(method.text_before(), "$ 我", "before the program echoes it");
    }

    #[test]
    fn a_composition_given_up_sends_nothing() {
        let method = Method::before("$ ");
        method.compose(0, "ㄨ");
        assert_eq!(method.compose(0, ""), [preedit("")]);
        assert_eq!(method.end(), []);
    }

    #[test]
    fn the_text_before_the_caret_is_read_and_composed_over() {
        let method = Method::before("PS C:\\> 😀ji3");
        assert_eq!(method.text_before(), "PS C:\\> 😀ji3");
        assert_eq!(method.compose(3, "我"), [erase(3), preedit("我")]);
        assert_eq!(method.end(), [commit("我"), preedit("")]);
        // A character outside the Basic Multilingual Plane is one Backspace, also when half of it stays the same.
        let method = Method::before("a😀");
        assert_eq!(method.compose(2, "😁"), [erase(1), preedit("😁")]);
        assert_eq!(method.end(), [commit("😁"), preedit("")]);
    }

    #[test]
    fn text_put_in_without_a_composition_is_sent_at_once() {
        let method = Method::before("$ ");
        let edits = method.edit(|context, cookie| unsafe {
            let text: Vec<u16> = "，".encode_utf16().collect();
            context.cast::<ITfInsertAtSelection>()?.InsertTextAtSelection(cookie, INSERT_TEXT_AT_SELECTION_FLAGS(0), &text).map(drop)
        });
        assert_eq!(edits, [commit("，")]);
    }

    #[test]
    fn a_character_that_may_still_change_is_not_sent() {
        let mut text = Text { text: "$ 하".encode_utf16().collect(), sent: "$ ".encode_utf16().collect(), ..Default::default() };
        text.settle(Some((2, 3)));
        assert_eq!(std::mem::take(&mut text.edits), [preedit("하")]);
        text.text = "$ 하나".encode_utf16().collect();
        text.settle(Some((3, 4)));
        assert_eq!(text.edits, [commit("하"), preedit("나")]);
    }

    #[test]
    fn the_echo_of_what_was_sent_is_no_change() {
        let method = Method::before("$ ");
        method.compose(0, "我");
        method.end();
        let store = &method.document.store;
        let change = |now: &str| store.take_over(ImeTarget::Popup, now.to_owned()).map(|change| (change.acpStart, change.acpOldEnd, change.acpNewEnd));
        assert_eq!(change("$ "), None, "not echoed yet: the document keeps what was sent");
        assert_eq!(change("$ 我"), None);
        assert_eq!(change("$ 我x"), Some((3, 3, 4)));
        assert_eq!(change("> "), Some((0, 4, 2)));
    }
}