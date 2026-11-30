use super::{
    item_data_provider::{create_pasteboard_file_url_provider, PasteboardFileUrlProvider},
    paste_observer::PasteObserver,
    paste_task::{FileContentsResponse, PasteTask},
};
use crate::{
    platform::unix::{
        filetype::FileDescription, FILECONTENTS_FORMAT_NAME, FILEDESCRIPTORW_FORMAT_NAME,
    },
    send_data, ClipboardFile, CliprdrError, CliprdrServiceContext, ProgressPercent,
};
use hbb_common::{allow_err, bail, log, ResultType};
use objc2::{msg_send_id, rc::autoreleasepool, rc::Id, runtime::ProtocolObject, ClassType};
use objc2_app_kit::{NSPasteboard, NSPasteboardItem, NSPasteboardTypeFileURL};
use objc2_foundation::{NSArray, NSString, NSURL};
use std::{
    io,
    path::Path,
    sync::{
        mpsc::{channel, Receiver, RecvTimeoutError, Sender},
        Arc, Mutex,
    },
    thread,
    time::Duration,
};

lazy_static::lazy_static! {
    static ref PASTE_OBSERVER_INFO: Arc<Mutex<Option<PasteObserverInfo>>> = Default::default();
}

pub const TEMP_FILE_PREFIX: &str = ".rustdesk_";
pub const RUSTDESK_FILE_URL_OWNER_FORMAT: &str = "com.rustdesk.file-url-owner";

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum FileUrlOwnership {
    None,
    Mixed,
    RustDeskOnly,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FileUrlInspection {
    pub ownership: FileUrlOwnership,
    pub external_urls: Vec<String>,
}

pub fn classify_pasteboard_item_types<I, S>(items: I, file_url_type: &str) -> FileUrlOwnership
where
    I: IntoIterator,
    I::Item: IntoIterator<Item = S>,
    S: AsRef<str>,
{
    let mut has_rustdesk = false;
    let mut has_external = false;
    for types in items {
        let mut has_file_url = false;
        let mut has_owner_marker = false;
        for ty in types {
            let ty = ty.as_ref();
            if ty == file_url_type {
                has_file_url = true;
            } else if ty == RUSTDESK_FILE_URL_OWNER_FORMAT {
                has_owner_marker = true;
            }
        }
        if has_file_url {
            if has_owner_marker {
                has_rustdesk = true;
            } else {
                has_external = true;
            }
        }
    }
    match (has_rustdesk, has_external) {
        (true, false) => FileUrlOwnership::RustDeskOnly,
        (true, true) => FileUrlOwnership::Mixed,
        (false, _) => FileUrlOwnership::None,
    }
}

fn item_type_names(item: &NSPasteboardItem) -> Vec<String> {
    unsafe {
        item.types()
            .iter()
            .map(|ty| ty.to_string())
            .collect::<Vec<_>>()
    }
}

pub fn pasteboard_file_url_ownership(pasteboard: &NSPasteboard) -> FileUrlOwnership {
    autoreleasepool(|_| unsafe {
        let Some(items) = pasteboard.pasteboardItems() else {
            return FileUrlOwnership::None;
        };
        let file_url_type = NSPasteboardTypeFileURL.to_string();
        let item_types: Vec<Vec<String>> =
            items.iter().map(|item| item_type_names(&item)).collect();
        classify_pasteboard_item_types(item_types, &file_url_type)
    })
}

fn general_pasteboard() -> Option<Id<NSPasteboard>> {
    unsafe { msg_send_id![NSPasteboard::class(), generalPasteboard] }
}

pub fn general_pasteboard_file_url_ownership() -> FileUrlOwnership {
    let Some(pasteboard) = general_pasteboard() else {
        return FileUrlOwnership::None;
    };
    pasteboard_file_url_ownership(&pasteboard)
}

pub fn pasteboard_inspect_file_urls(pasteboard: &NSPasteboard) -> FileUrlInspection {
    autoreleasepool(|_| unsafe {
        let Some(items) = pasteboard.pasteboardItems() else {
            return FileUrlInspection {
                ownership: FileUrlOwnership::None,
                external_urls: vec![],
            };
        };
        let file_url_type = NSPasteboardTypeFileURL.to_string();
        let mut item_types = Vec::with_capacity(items.len());
        let mut external_items = Vec::new();
        for item in items.iter() {
            let types = item_type_names(&item);
            let is_external_file = types.iter().any(|ty| ty == &file_url_type)
                && !types.iter().any(|ty| ty == RUSTDESK_FILE_URL_OWNER_FORMAT);
            if is_external_file {
                external_items.push(item);
            }
            item_types.push(types);
        }
        let ownership = classify_pasteboard_item_types(item_types, &file_url_type);
        let external_urls = if ownership == FileUrlOwnership::Mixed {
            let mut urls = Vec::new();
            for item in external_items {
                if let Some(url_str) = item.stringForType(NSPasteboardTypeFileURL) {
                    if let Some(url) = NSURL::URLWithString(&url_str) {
                        if let Some(path) = url.path() {
                            urls.push(path.to_string());
                        }
                    }
                }
            }
            urls
        } else {
            vec![]
        };
        FileUrlInspection {
            ownership,
            external_urls,
        }
    })
}

pub fn general_pasteboard_inspect_file_urls() -> FileUrlInspection {
    let Some(pasteboard) = general_pasteboard() else {
        return FileUrlInspection {
            ownership: FileUrlOwnership::None,
            external_urls: vec![],
        };
    };
    pasteboard_inspect_file_urls(&pasteboard)
}

fn build_lazy_file_url_item(
    provider: Id<PasteboardFileUrlProvider>,
) -> Result<Id<NSPasteboardItem>, CliprdrError> {
    unsafe {
        let types = NSArray::from_vec(vec![NSString::from_str(
            &NSPasteboardTypeFileURL.to_string(),
        )]);
        let item = NSPasteboardItem::new();
        if !item.setDataProvider_forTypes(&ProtocolObject::from_id(provider), &types) {
            return Err(CliprdrError::CommonError {
                description: "failed to set file url data provider".to_string(),
            });
        }
        // Attach the ownership marker eagerly before writeObjects so watchers
        // recognize RustDesk items via item.types() without triggering public.file-url.
        if !item.setString_forType(
            &NSString::from_str("1"),
            &NSString::from_str(RUSTDESK_FILE_URL_OWNER_FORMAT),
        ) {
            return Err(CliprdrError::CommonError {
                description: "failed to set file url owner marker".to_string(),
            });
        }
        Ok(item)
    }
}

fn write_lazy_file_url_item(
    pasteboard: &NSPasteboard,
    provider: Id<PasteboardFileUrlProvider>,
) -> Result<(), CliprdrError> {
    let item = build_lazy_file_url_item(provider)?;
    unsafe {
        pasteboard.clearContents();
        if !pasteboard.writeObjects(&Id::cast(NSArray::from_vec(vec![item]))) {
            return Err(CliprdrError::CommonError {
                description: "failed to write objects".to_string(),
            });
        }
    }
    Ok(())
}

#[derive(Default, Debug, Clone, PartialEq)]
pub(super) struct PasteObserverInfo {
    pub file_descriptor_id: i32,
    pub conn_id: i32,
    pub source_path: String,
    pub target_path: String,
}

impl PasteObserverInfo {
    fn exit_msg() -> Self {
        Self::default()
    }
}

struct ContextInfo {
    tx: Sender<io::Result<PasteObserverInfo>>,
    handle: thread::JoinHandle<()>,
}

pub struct PasteboardContext {
    pasteboard: Id<NSPasteboard>,
    observer: Arc<Mutex<PasteObserver>>,
    tx_handle: Option<ContextInfo>,
    tx_remove_file: Option<Sender<String>>,
    remove_file_handle: Option<thread::JoinHandle<()>>,
    tx_paste_task: Sender<FileContentsResponse>,
    paste_task: Arc<Mutex<PasteTask>>,
}

unsafe impl Send for PasteboardContext {}
unsafe impl Sync for PasteboardContext {}

impl Drop for PasteboardContext {
    fn drop(&mut self) {
        self.observer.lock().unwrap().stop();
        if let Some(tx_handle) = self.tx_handle.take() {
            if tx_handle.tx.send(Ok(PasteObserverInfo::exit_msg())).is_ok() {
                tx_handle.handle.join().ok();
            }
        }
    }
}

impl CliprdrServiceContext for PasteboardContext {
    fn set_is_stopped(&mut self) -> Result<(), CliprdrError> {
        Ok(())
    }

    fn empty_clipboard(&mut self, conn_id: i32) -> Result<bool, CliprdrError> {
        Ok(self.empty_clipboard_(conn_id))
    }

    fn server_clip_file(&mut self, conn_id: i32, msg: ClipboardFile) -> Result<(), CliprdrError> {
        self.server_clip_file_(conn_id, msg)
    }

    fn get_progress_percent(&self) -> Option<ProgressPercent> {
        self.paste_task.lock().unwrap().progress_percent()
    }

    fn cancel(&mut self) {
        self.paste_task.lock().unwrap().cancel();
    }
}

impl PasteboardContext {
    fn init(&mut self) {
        let (tx_remove_file, rx_remove_file) = channel();
        let handle_remove_file = Self::init_thread_remove_file(rx_remove_file);
        self.tx_remove_file = Some(tx_remove_file.clone());
        self.remove_file_handle = Some(handle_remove_file);

        let (tx, rx) = channel();
        let observer: Arc<Mutex<PasteObserver>> = self.observer.clone();
        let handle = Self::init_thread_observer(tx_remove_file, rx, observer);
        self.tx_handle = Some(ContextInfo { tx, handle });
    }

    fn init_thread_observer(
        tx_remove_file: Sender<String>,
        rx: Receiver<io::Result<PasteObserverInfo>>,
        observer: Arc<Mutex<PasteObserver>>,
    ) -> thread::JoinHandle<()> {
        let exit_msg = PasteObserverInfo::exit_msg();
        thread::spawn(move || loop {
            match rx.recv() {
                Ok(Ok(task_info)) => {
                    if task_info == exit_msg {
                        log::debug!("pasteboard item data provider: exit");
                        break;
                    }
                    tx_remove_file.send(task_info.source_path.clone()).ok();
                    observer.lock().unwrap().start(task_info);
                }
                Ok(Err(e)) => {
                    log::error!("pasteboard item data provider, inner error: {e}");
                }
                Err(e) => {
                    log::error!("pasteboard item data provider, error: {e}");
                    break;
                }
            }
        })
    }

    fn init_thread_remove_file(rx: Receiver<String>) -> thread::JoinHandle<()> {
        thread::spawn(move || {
            let mut cur_file: Option<String> = None;
            loop {
                match rx.recv_timeout(Duration::from_secs(30)) {
                    Ok(path) => {
                        if let Some(file) = cur_file.take() {
                            if !file.is_empty() {
                                std::fs::remove_file(&file).ok();
                            }
                        }
                        if !path.is_empty() {
                            cur_file = Some(path);
                        }
                    }
                    Err(e) => {
                        if let Some(file) = cur_file.take() {
                            if !file.is_empty() {
                                std::fs::remove_file(&file).ok();
                            }
                        }
                        if e == RecvTimeoutError::Disconnected {
                            break;
                        }
                    }
                }
            }
        })
    }

    // Just removing the file can also make paste option in the context menu disappear.
    fn empty_clipboard_(&mut self, _conn_id: i32) -> bool {
        self.tx_remove_file
            .as_ref()
            .map(|tx| tx.send("".to_string()).ok());
        true
    }

    fn temp_files_count() -> usize {
        let mut count = 0;
        if let Ok(entries) = std::fs::read_dir("/tmp") {
            for entry in entries {
                if let Ok(entry) = entry {
                    let path = entry.path();
                    if path.is_file() {
                        if let Some(file_name) = path.file_name() {
                            if let Some(file_name_str) = file_name.to_str() {
                                if file_name_str.starts_with(TEMP_FILE_PREFIX) {
                                    count += 1;
                                }
                            }
                        }
                    }
                }
            }
        }
        count
    }

    fn server_clip_file_(&mut self, conn_id: i32, msg: ClipboardFile) -> Result<(), CliprdrError> {
        match msg {
            ClipboardFile::FormatList { format_list } => {
                let temp_files = Self::temp_files_count();
                if temp_files >= 3 {
                    // The temp files should be 0 or 1 in normal case.
                    // We should not continue to paste files if there are more than 3 temp files.
                    return Err(CliprdrError::CommonError {
                        description: format!(
                            "too many temp files, current: {}, limit: {}",
                            temp_files, 3
                        ),
                    });
                }

                let task_lock = self.paste_task.lock().unwrap();
                if !task_lock.is_finished() {
                    return Err(CliprdrError::CommonError {
                        description: "previous file paste task is not finished".to_string(),
                    });
                }
                self.handle_format_list(conn_id, format_list)?;
            }
            ClipboardFile::FormatDataResponse {
                msg_flags,
                format_data,
            } => {
                self.handle_format_data_response(conn_id, msg_flags, format_data)?;
            }
            ClipboardFile::FileContentsResponse {
                msg_flags,
                stream_id,
                requested_data,
            } => {
                self.handle_file_contents_response(conn_id, msg_flags, stream_id, requested_data)?;
            }
            ClipboardFile::TryEmpty => self.handle_try_empty(conn_id),
            _ => {}
        }
        Ok(())
    }

    fn handle_format_list(
        &self,
        conn_id: i32,
        format_list: Vec<(i32, String)>,
    ) -> Result<(), CliprdrError> {
        if let Some(tx_handle) = self.tx_handle.as_ref() {
            if !format_list
                .iter()
                .find(|(_, name)| name == FILECONTENTS_FORMAT_NAME)
                .map(|(id, _)| *id)
                .is_some()
            {
                return Err(CliprdrError::CommonError {
                    description: "no file contents format found".to_string(),
                });
            };
            let Some(file_descriptor_id) = format_list
                .iter()
                .find(|(_, name)| name == FILEDESCRIPTORW_FORMAT_NAME)
                .map(|(id, _)| *id)
            else {
                return Err(CliprdrError::CommonError {
                    description: "no file descriptor format found".to_string(),
                });
            };

            autoreleasepool(|_| self.set_clipboard_item(tx_handle, conn_id, file_descriptor_id))?;
        } else {
            return Err(CliprdrError::CommonError {
                description: "pasteboard context is not inited".to_string(),
            });
        }
        Ok(())
    }

    fn set_clipboard_item(
        &self,
        tx_handle: &ContextInfo,
        conn_id: i32,
        file_descriptor_id: i32,
    ) -> Result<(), CliprdrError> {
        let tx = tx_handle.tx.clone();
        let provider = create_pasteboard_file_url_provider(
            PasteObserverInfo {
                file_descriptor_id,
                conn_id,
                source_path: "".to_string(),
                target_path: "".to_string(),
            },
            tx,
        );
        write_lazy_file_url_item(&self.pasteboard, provider)
    }

    fn handle_format_data_response(
        &self,
        conn_id: i32,
        msg_flags: i32,
        format_data: Vec<u8>,
    ) -> Result<(), CliprdrError> {
        log::debug!("handle format data response, msg_flags: {msg_flags}");
        if msg_flags != 0x1 {
            // return failure message?
        }

        let mut task_lock = self.paste_task.lock().unwrap();
        let target_dir = PASTE_OBSERVER_INFO
            .lock()
            .unwrap()
            .as_ref()
            .map(|task| task.target_path.clone());
        // unreachable in normal case
        let Some(target_dir) = target_dir.as_ref().map(|d| Path::new(d).parent()).flatten() else {
            return Err(CliprdrError::CommonError {
                description: "failed to get parent path".to_string(),
            });
        };
        // unreachable in normal case
        if !target_dir.exists() {
            return Err(CliprdrError::CommonError {
                description: "target path does not exist".to_string(),
            });
        }
        let target_dir = target_dir.to_owned();
        match FileDescription::parse_file_descriptors(format_data, conn_id) {
            Ok(files) => {
                task_lock.start(target_dir, files);
                Ok(())
            }
            Err(e) => {
                PASTE_OBSERVER_INFO
                    .lock()
                    .unwrap()
                    .replace(PasteObserverInfo::default());
                Err(e)
            }
        }
    }

    fn handle_file_contents_response(
        &self,
        conn_id: i32,
        msg_flags: i32,
        stream_id: i32,
        requested_data: Vec<u8>,
    ) -> Result<(), CliprdrError> {
        log::debug!("handle file contents response");
        self.tx_paste_task
            .send(FileContentsResponse {
                conn_id,
                msg_flags,
                stream_id,
                requested_data,
            })
            .ok();
        Ok(())
    }

    fn handle_try_empty(&mut self, conn_id: i32) {
        log::debug!("empty_clipboard called");
        let ret = self.empty_clipboard_(conn_id);
        log::debug!(
            "empty_clipboard called, conn_id {}, return {}",
            conn_id,
            ret
        );
    }
}

fn handle_paste_result(task_info: &PasteObserverInfo) {
    log::info!(
        "file {} is pasted to {}",
        &task_info.source_path,
        &task_info.target_path
    );
    if Path::new(&task_info.target_path).parent().is_none() {
        log::error!(
            "failed to get parent path of {}, no need to perform pasting",
            &task_info.target_path
        );
        return;
    }

    PASTE_OBSERVER_INFO
        .lock()
        .unwrap()
        .replace(task_info.clone());
    // to-do: add a timeout to clear data in `PASTE_OBSERVER_INFO`.
    std::fs::remove_file(&task_info.source_path).ok();
    std::fs::remove_file(&task_info.target_path).ok();
    let data = ClipboardFile::FormatDataRequest {
        requested_format_id: task_info.file_descriptor_id,
    };
    allow_err!(send_data(task_info.conn_id as _, data));
}

#[inline]
pub fn create_pasteboard_context() -> ResultType<Box<PasteboardContext>> {
    let Some(pasteboard) = general_pasteboard() else {
        bail!("failed to get general pasteboard");
    };
    let mut observer = PasteObserver::new();
    observer.init(handle_paste_result)?;
    let (tx, rx) = channel();
    let mut context = Box::new(PasteboardContext {
        pasteboard,
        observer: Arc::new(Mutex::new(observer)),
        tx_handle: None,
        tx_remove_file: None,
        remove_file_handle: None,
        tx_paste_task: tx,
        paste_task: Arc::new(Mutex::new(PasteTask::new(rx))),
    });
    context.init();
    Ok(context)
}

#[cfg(test)]
mod tests {
    use super::*;
    use objc2_app_kit::NSPasteboardTypeString;

    fn make_lazy_item(tx: Sender<io::Result<PasteObserverInfo>>) -> Id<NSPasteboardItem> {
        let provider = create_pasteboard_file_url_provider(
            PasteObserverInfo {
                file_descriptor_id: 1,
                conn_id: 42,
                source_path: String::new(),
                target_path: String::new(),
            },
            tx,
        );
        build_lazy_file_url_item(provider).unwrap()
    }

    fn make_external_file_item(url: &str) -> Id<NSPasteboardItem> {
        unsafe {
            let item = NSPasteboardItem::new();
            assert!(item.setString_forType(&NSString::from_str(url), NSPasteboardTypeFileURL));
            item
        }
    }

    fn make_text_item(text: &str) -> Id<NSPasteboardItem> {
        unsafe {
            let item = NSPasteboardItem::new();
            assert!(item.setString_forType(&NSString::from_str(text), NSPasteboardTypeString));
            item
        }
    }

    #[test]
    fn classify_pasteboard_item_types_handles_ownership_variants() {
        let file_url = "public.file-url";
        assert_eq!(
            classify_pasteboard_item_types(
                [vec![file_url, RUSTDESK_FILE_URL_OWNER_FORMAT]],
                file_url,
            ),
            FileUrlOwnership::RustDeskOnly
        );
        assert_eq!(
            classify_pasteboard_item_types([vec![file_url]], file_url),
            FileUrlOwnership::None
        );
        assert_eq!(
            classify_pasteboard_item_types(
                [vec![
                    "public.utf8-plain-text",
                    RUSTDESK_FILE_URL_OWNER_FORMAT
                ]],
                file_url,
            ),
            FileUrlOwnership::None
        );
        assert_eq!(
            classify_pasteboard_item_types([vec![file_url], vec![file_url]], file_url),
            FileUrlOwnership::None
        );
        assert_eq!(
            classify_pasteboard_item_types(
                [
                    vec!["public.utf8-plain-text"],
                    vec![file_url, RUSTDESK_FILE_URL_OWNER_FORMAT],
                ],
                file_url,
            ),
            FileUrlOwnership::RustDeskOnly
        );
        assert_eq!(
            classify_pasteboard_item_types(
                [
                    vec![file_url, RUSTDESK_FILE_URL_OWNER_FORMAT],
                    vec![file_url],
                ],
                file_url,
            ),
            FileUrlOwnership::Mixed
        );
    }

    #[test]
    fn ownership_check_skips_lazy_provider_until_external_read() {
        autoreleasepool(|_| unsafe {
            let pasteboard = NSPasteboard::pasteboardWithUniqueName();
            let (tx, rx) = channel();
            let provider = create_pasteboard_file_url_provider(
                PasteObserverInfo {
                    file_descriptor_id: 7,
                    conn_id: 9,
                    source_path: String::new(),
                    target_path: String::new(),
                },
                tx,
            );
            write_lazy_file_url_item(&pasteboard, provider).unwrap();

            assert_eq!(
                pasteboard_file_url_ownership(&pasteboard),
                FileUrlOwnership::RustDeskOnly
            );
            assert!(
                rx.try_recv().is_err(),
                "ownership inspection must not invoke lazy file-url provider"
            );

            // An external consumer (e.g., Finder) requesting public.file-url still triggers it.
            let url = pasteboard
                .stringForType(NSPasteboardTypeFileURL)
                .expect("external read should resolve lazy file URL")
                .to_string();
            let task_info = rx
                .try_recv()
                .expect("external read should notify provider channel")
                .expect("provider should create placeholder file");
            assert!(url.ends_with(&task_info.source_path));
            assert!(Path::new(&task_info.source_path).exists());

            // Marker remains discoverable after AppKit resolves and caches the file URL.
            assert_eq!(
                pasteboard_file_url_ownership(&pasteboard),
                FileUrlOwnership::RustDeskOnly
            );
            let items = pasteboard.pasteboardItems().unwrap();
            assert!(item_type_names(&items.objectAtIndex(0))
                .iter()
                .any(|ty| ty == RUSTDESK_FILE_URL_OWNER_FORMAT));
            std::fs::remove_file(&task_info.source_path).ok();
        });
    }

    #[test]
    fn nspasteboard_multiple_items_and_replacement_preserve_ownership() {
        autoreleasepool(|_| unsafe {
            let pasteboard = NSPasteboard::pasteboardWithUniqueName();

            // External files only -> FileUrlOwnership::None
            pasteboard.clearContents();
            assert!(pasteboard.writeObjects(&Id::cast(NSArray::from_vec(vec![
                make_external_file_item("file:///Users/test/a.txt"),
                make_external_file_item("file:///Users/test/b.txt"),
            ]))));
            assert_eq!(
                pasteboard_file_url_ownership(&pasteboard),
                FileUrlOwnership::None
            );

            // Text item + RustDesk lazy file item -> RustDeskOnly, provider stays untriggered
            let (tx1, rx1) = channel();
            pasteboard.clearContents();
            assert!(pasteboard.writeObjects(&Id::cast(NSArray::from_vec(vec![
                make_text_item("hello"),
                make_lazy_item(tx1),
            ]))));
            assert_eq!(
                pasteboard_inspect_file_urls(&pasteboard),
                FileUrlInspection {
                    ownership: FileUrlOwnership::RustDeskOnly,
                    external_urls: vec![],
                }
            );
            assert!(rx1.try_recv().is_err());

            // Mixed RustDesk lazy file item + external file item -> single snapshot reads only external URL
            let (tx2, rx2) = channel();
            pasteboard.clearContents();
            assert!(pasteboard.writeObjects(&Id::cast(NSArray::from_vec(vec![
                make_lazy_item(tx2),
                make_external_file_item("file:///Users/test/c.txt"),
            ]))));
            assert_eq!(
                pasteboard_inspect_file_urls(&pasteboard),
                FileUrlInspection {
                    ownership: FileUrlOwnership::Mixed,
                    external_urls: vec!["/Users/test/c.txt".to_string()],
                }
            );
            assert!(rx2.try_recv().is_err());

            // Replacing clipboard with plain text clears ownership state
            pasteboard.clearContents();
            assert!(
                pasteboard.writeObjects(&Id::cast(NSArray::from_vec(vec![make_text_item(
                    "replaced"
                ),])))
            );
            assert_eq!(
                pasteboard_file_url_ownership(&pasteboard),
                FileUrlOwnership::None
            );
        });
    }
}
