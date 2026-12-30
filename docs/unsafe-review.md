# Reviewing the FreeRDP engine's `unsafe` code

**Status: not yet reviewed by a person.** `crates/transom-view-freerdp` has about 280
`unsafe` sites: blocks, functions, C callbacks and `Send`/`Sync` impls. Every block
carries a `// SAFETY:` note, every `unsafe fn` a `# Safety` contract, and every site
was written with AI assistance. Treat the notes as claims to check, not as evidence.
This guide orders the review by risk: how directly data a server controls reaches the
code. The rest of the workspace denies `unsafe` (`unsafe_code = "deny"`); the C API
and macOS crates are small and not covered here. The Android, sandbox and Windows
crates have sections of their own: [Android](#the-android-crate),
[sandbox](#the-sandbox-crate), [Windows](#the-windows-crate).

`scripts/unsafe-inventory.py` prints every site by file and function, with line
numbers, and flags any without a note (name `crates/transom-android`,
`crates/transom-view-sandbox` or `crates/transom-view-win32` for those crates'). For
each site, check two things:
- the note states the real precondition;
- the code around it actually establishes that precondition.

Findings go in issues linked from [#18](https://github.com/jm2/transom/issues/18).

## What everything rests on

1. **The context and its lifetime.**
   - FreeRDP allocates `ContextSize` bytes for a `TransomContext`: its `rdpClientContext`, then a pointer to `State`.
   - `state(ctx)` casts back to it.
   - `run()` keeps `State` alive until after `freerdp_client_context_free`, so no callback can see a dangling pointer.
2. **Threads.**
   - The engine thread runs the connection and its event loop.
   - FreeRDP runs some channel callbacks on its own threads, and serialises paints.
   - Everything a callback touches in `State` must be safe to share: a `Mutex`, an atomic, or data that never changes.
3. **Buffers FreeRDP owns.** A Rust slice over FreeRDP memory must use exactly its bounds:
   - the GDI primary buffer is `stride × height`;
   - a GFX surface is `scanline × height`, with `scanline ≥ width × 4`;
   - a PDU array is its pointer plus its count field, allocated by FreeRDP's parser.

   Every rectangle that comes from a server is clipped to the surface before anything is indexed (`clip`, `Rect::clip`, `intersect`), and `rect16` saturates rather than wrapping.
4. **Strings.** `CStr::from_ptr` needs a NUL terminator. Use it only on strings FreeRDP produced (settings, error names, parsed names), never on raw PDU bytes.
5. **Ownership across the boundary.** Memory is freed by the side that allocated it:
   - credential strings FreeRDP owns are zeroed and then replaced (`replace_cstring`, `wipe`);
   - pointer images are `Box::into_raw` / `Box::from_raw` pairs;
   - FFmpeg frames go back to FFmpeg;
   - dmabuf file descriptors have exactly one owner.
6. **Signatures and layouts.**
   - Each `extern "C"` function must match the prototype the C side expects. PubSub handlers are registered through a variadic function, so the compiler checks nothing there.
   - `#[repr(C)]` mirrors must match the C layout. `StateChangedArgs` mirrors FreeRDP's `StateChangedEventArgs`: a compile-time check compares its size and field offsets with the bindings, and the event's recorded size guards it at run time.

## Tier 1: server data reaches the code

| Area | Functions | Check especially |
|---|---|---|
| GFX surfaces, H.264 layers (`gfxvideo.rs`) | `surface_command`, `solid_fill`, `surface_to_surface`, `surface_to_cache`, `cache_to_surface`, `create_surface`, `delete_surface`, `reset_graphics`, `map_output`, `map_scaled_output`, `map_window`, `map_scaled_window`, `end_frame`, and the helpers `read_back`, `invalidate`, `verify`, `before_write`, `bound`, `flatten`, `through` | Surface IDs are looked up, never trusted. Rectangles and points are clipped before indexing. Counts: an AVC420 command with more than `MAX_REGION_RECTS` region rectangles is decoded but its pixels are skipped; `MAX_COMMAND_RECTS` (per command) and `MAX_SURFACE_RECTS` (per surface) only switch strategy, sending the video pixels to the framebuffer instead of refusing. `read_back` writes into FreeRDP's surface, so it needs `width × 4 ≤ scanline`, and adds to the surface's invalid region the way FreeRDP does (`invalidate`: its bounding box past 256 rectangles). FreeRDP checks a surface's output origin only against 32766, so the renderer clips layers to the desktop. The bitstream slice is bounded by FreeRDP's parsed length. Hardware decoders are capped (`MAX_HW_DECODERS`), and once one fails (to decode, or to be created) no new one is created for the session (`Fallback::Failed`, `fall_back`); those already decoding keep theirs until they fail. |
| Screen updates (`engine.rs`) | `end_paint`, `copy_rects`, `begin_paint`, `desktop_resize`, `refuse`, `refuse_oversized`, `clear_primary`, `primary_hwnd` | Invalid regions are clipped to the GDI size. `ninvalid` stays within the region array FreeRDP allocated; past `MAX_DAMAGE_RECTS` only the bounding rectangle FreeRDP keeps is copied. The desktop size comes from the server: `refuse_oversized` ends the session before GDI or the shared frame allocate one past the cap (`MAX_REMOTE_DESKTOP_PIXELS`, 2^27 pixels), and the frame is allocated fallibly, zeroed and unwritten. After `gdi_resize`, the primary buffer is `stride × height`; a failed `gdi_resize` leaves `primary` NULL, which `primary_hwnd` reports as null, and the session is ended. |
| Pointer images (`engine.rs`) | `pointer_new`, `pointer_set`, `pointer_set_null`, `pointer_set_default`, `pointer_free`, `pointer_set_position` | The `width × height × 4` allocation is sized by the server: confirm FreeRDP caps pointer sizes before this point. The mask lengths are handed to FreeRDP's converter. The image `Box` is created in `pointer_new` and freed exactly once in `pointer_free`. |
| Clipboard (`cliprdr.rs`) | `server_format_list`, `server_format_list_response`, `server_format_data_request`, `server_format_data_response`, `server_file_contents_request`, `server_file_contents_response`, `server_capabilities`, `monitor_ready` | Format counts and names come from FreeRDP's parser (names NUL-terminated). The `dataLen` and `cbRequested` slices are bounded. A file-contents answer is taken only for a stream ID we asked for (`file_pending`), and only up to the length we asked for; at most `MAX_FILE_READS` of the server's own file-contents requests are passed on unanswered (`file_serving`), the rest refused, and an answer is sent only for a request still in progress on the current channel, for the stream ID that request had; the list indices and offsets a server asks for are checked against the file list that was offered, and offsets limited to each file's offered size, in transom-view's clipboard bridge. Sizes are checked before anything is copied (format data against `MAX_CLIP_BYTES`); FreeRDP itself has already reassembled the PDU at the length the server stated. |
| Certificates, credentials, gateway messages, logon notices (`engine.rs`) | `verify_certificate_ex`, `verify_changed_certificate_ex`, `verify_cert`, `authenticate_ex`, `present_gateway_message`, `logon_error_info` | The server's certificate fields arrive as C strings. Credential buffers are replaced and zeroed with FreeRDP's allocator, and a reply is never written into a buffer FreeRDP didn't size for it. Passwords leave FreeRDP's settings, and the copy it starts a redirection from, once it is done with them (`forget`, `done_with`). An RD Gateway's message is a pointer into the gateway's packet and a length in bytes, not NUL-terminated: it is read as at most `length` bytes (FreeRDP checked they are in the packet), capped at `MAX_GATEWAY_MESSAGE_BYTES`, and as bytes, since the UTF-16 needn't be aligned there; a null pointer is an empty message. A logon notice is two numbers from the server, named by FreeRDP's lookups, which return a static string for any value. |
| Channels, events (`engine.rs`) | `on_channel_connected`, `on_channel_disconnected`, `disp_caps`, `on_state_change`, `redirect` | A channel's interface pointer is cast only after its name matches. The server's Display Control limits are only logged (`disp_caps`), not applied: the layouts sent stay within MS-RDPEDISP's own limits (200–8192 pixels per monitor, at most 16 monitors) whatever the server announced. The event layout mirror is guarded by the size check. A connection follows at most `MAX_REDIRECTIONS` server redirections (`redirect`); FreeRDP follows one that arrives while connecting from inside that attempt, so that also bounds the recursion. |
| Hardware decoding (`hwdec.rs`) | `decode`, `download`, `export`, `get_format`, `size` | Decoded planes are `linesize × rows`, with `ceil(height / 2)` chroma rows. `get_format` walks a terminated list. dmabuf export: descriptor and plane counts, and who owns the file descriptors. |

## Tier 2: lifetimes, threads and ownership

There's no server data here, but a mistake is still memory corruption.

| File | Functions |
|---|---|
| `engine.rs` | `client_new` (entry points, `ContextSize`), `run`, `session`, `connect_and_loop`, `event_loop` (64 handles: the waker, then up to 63 from FreeRDP), `state`, `pre_connect` / `post_disconnect` (subscribe and unsubscribe in pairs), `load_channels` (it deletes channel entries from FreeRDP's settings, which FreeRDP frees: only before an attempt's channels load, when the last attempt's are already freed), `post_connect`, `connect`, `wake`, `abort`, `replace_cstring`, `wipe`; `impl Send`/`impl Sync for FreeRdpWaker` and its `Drop` (`drop`). `choose_smartcard` and `retry_dialog` only decline (the second reads FreeRDP's module name, a C string). |
| `cliprdr.rs` | `attach`, `state_of` |
| `gfxvideo.rs` | `attach`, `detach`, `state_of`, `with_hooks`, `fall_back`, `all_to_software`, `fall_back_to_software`, `unmappable`. The hooks run on the graphics channel's thread. `attach` replaces FreeRDP's function pointers and nothing restores them: that is harmless only because FreeRDP's GDI sets every one again whenever a graphics channel opens (before `attach`, which won't wrap its own hooks), and a hook that finds no state (after `detach`, or once GDI has cleared `custom`) returns without doing anything. |
| `hwdec.rs` | `new`, the `Drop` impls (`drop`), `impl Send for H264Decoder` and `HwFrame` |

For each, check:
- every stored raw pointer outlives its uses;
- every `Send`/`Sync` impl is true, given what actually crosses threads and what is locked.

## Tier 3: plain calls into FreeRDP and FFmpeg

`apply_settings`, `add_devices`, `send_input`, `send_ctrl_alt_del`, `send_layout`,
`classify_error`, `rcg_refused`, `freerdp_version`, `freerdp_supported`,
`h264_available`, `rdpear_available`, `loaded_channels`, `cstr_lossy`, `cstr_opt`, `forget`,
`forget_logged` (`engine.rs`); `set_local_formats`,
`send_format_list`, `request`, `reply`, `file_request`, `send_file_reply` (`cliprdr.rs`);
`available`, `cstr` (`hwdec.rs`).

Check that each argument is valid for its call: pointers non-null, `CString`s kept
alive across the call, and lengths matching their buffers.

The same goes for `use_own_folders`, `folders`, `owned_path` and `current`
(`sysconfig.rs`). `use_own_folders` sets FreeRDP's application details, globals FreeRDP
reads without a lock: it must run before any engine thread exists. On Windows,
`sysconfig.rs` also reads file security and reparse tags (`inspect`, `read_aces`,
`sid_string`, `current_user`, and the `Drop` impls (`drop`) of `Handle` and `Local`):
check that every handle and every `LocalAlloc` buffer is freed exactly once, that the
owner and DACL pointers are used only while their security descriptor lives, and that
`read_aces` reads an ACE's mask only when the ACE is long enough, and its SID only for
the two types laid out as `ACCESS_ALLOWED_ACE`. `in_app_container` reads one `DWORD`
of token information, and closes the token.

## The Android crate

`crates/transom-android` (about 30 sites, not reviewed by a person either) calls Java
through JNI. No server data reaches it, but passwords pass through it, and so do links
and `.rdp` files from other apps, web pages among them. Check:
- `jni.rs`: each call runs on a thread attached to the JavaVM; local references end with
  the frame `with_env` opens; a pending Java exception is cleared before the next call;
  the array lengths are the array's own.
- `platform.rs`: every method name and signature matches `Platform.java` in
  `build-aux/android/java/`, and so do the two native methods it declares (`init`,
  `event`), which Java may call from any thread.

## The sandbox crate

`crates/transom-view-sandbox` (about 40 sites, in `src/linux/sys.rs` and
`src/macos/sys.rs`, not reviewed by a person either) makes the system calls neither
std nor rustix wraps: on Linux landlock's three, on macOS `sandbox_init`, and on both
closing inherited descriptors and the self-test's probes. No server data reaches it;
it runs once, before the session starts. Check:
- `RulesetAttr` and `PathBeneathAttr` match `include/uapi/linux/landlock.h` (the second
  is packed), and the size passed is the struct's;
- the `extern "C"` block in `src/macos/sys.rs` matches the SDK's declarations:
  `sandbox_init` and `sandbox_free_error` in `<sandbox.h>`, `_dyld_image_count` and
  `_dyld_get_image_name` in `<mach-o/dyld.h>`, `bootstrap_port` and
  `bootstrap_look_up` in `<servers/bootstrap.h>`, `mach_task_self_` and
  `mach_port_deallocate` in `<mach/mach.h>`;
- `sandbox_init`'s error string is freed once, with `sandbox_free_error`, and only when
  it is set;
- `close_inherited` closes only descriptors without close-on-exec, which no Rust
  object owns (std opens everything with close-on-exec), so no `OwnedFd` is left
  dangling; on macOS also only files, sockets, pipes and POSIX shared memory and
  semaphores, not the kqueues the system's libraries open;
- the buffer `proc_pidinfo(PROC_PIDLISTFDS)` fills is as long as the size passed, and
  only the entries it reports writing are read;
- each probe's pointers are valid for the call, or deliberately null or zero where the
  kernel refuses before reading them, and the port `bootstrap_look_up` returns is
  deallocated.

## The Windows crate

`crates/transom-view-win32` (about 80 sites, not reviewed by a person either) calls
Win32 and ntdll for transom-view's clipboard bridge, for the app, and for the engine
helper's sandbox. No server data reaches its `unsafe` code, but the remote picks which
of the files a copy offered it reads, and those are walked and opened through this
crate. Check:
- `fs.rs`: `open_in` builds its `UNICODE_STRING` from the name it was given (length in
  bytes, within `u16`), passes the folder's handle as `RootDirectory`, and takes
  ownership of the new handle only when `NtCreateFile` succeeds; `query` is called only
  with the structure its class writes; `names` gives `GetFileInformationByHandleEx` a
  buffer as long as it says, 8-byte aligned. The entries in that buffer are parsed by
  `dirinfo.rs`, safe code that checks every offset and length (its tests run on any
  system).
- `fs.rs` again, for what it promises rather than for memory safety: a folder being
  walked is held without `FILE_SHARE_DELETE`, its entries are opened relative to that
  handle with `FILE_OPEN_REPARSE_POINT`, a reparse point that is a name surrogate is
  never followed, and a file is read only while its `FileId` is the one offered.
- `clipboard.rs` and `wer.rs`: plain calls; the format name passed to Windows is
  NUL-terminated.
- `tests/clipboard.rs`, test code that copies to a clipboard of its own: its process
  moves to a new window station before anything is copied, so the test can't take over
  the clipboard of whoever runs it; the memory given to `SetClipboardData` is freed
  only if Windows refused it.
- `sandbox.rs` (the engine helper's AppContainer, ADR 0010), for memory safety: every
  string passed is NUL-terminated (`wide`), and the environment block ends in two NULs
  (`cmdline.rs`, safe code with its own tests); a SID is copied out of the buffer
  Windows allocated (`Sid::copy_of`, into one of `SECURITY_MAX_SID_SIZE`) before that is
  freed, with the function that allocated it (`FreeSid`, `LocalFree`, `CoTaskMemFree`);
  the attribute list (`AttributeList`) borrows each value it is given for as long as it
  lives, and is deleted once; handles from Windows are owned (`OwnedHandle`) only when
  the call succeeded; `duplicate` takes a handle value from the command line and only
  duplicates it, so a wrong one fails or names another of the helper's own handles,
  never one it closes; `IoThread` is cancelled only while its thread is registered as
  in a call (`pipe.rs` in `transom-view-ipc` holds that rule).
- `sandbox.rs` again, for what it promises: the program inherits only the handles in
  its handle list, which `spawn` makes inheritable just before `CreateProcessW` and
  closes right after; the process is in its job before its first thread runs
  (`CREATE_SUSPENDED`, `AssignProcessToJobObject`, then `ResumeThread`), and is killed
  if that fails; the mitigation and child-process policies are set at creation.
  `selftest.rs` checks, from inside an AppContainer (on Windows only), that a handle
  it wasn't given isn't there and that it can't start a program. Nothing tests the
  job's assignment before the first thread runs, or the kill when assignment fails:
  those rest on this review.

## Tools

- **Nothing in CI yet.** No sanitizer or fuzzer runs in CI; the fuzz targets below are run by hand.
- **AddressSanitizer:** build with `RUSTFLAGS=-Zsanitizer=address cargo +nightly build --target x86_64-unknown-linux-gnu -p transom-view-freerdp --example spike`. Run the spike against the test servers (`scripts/test-servers.sh up`, `scripts/winvm.sh`) with the clipboard, drives and H.264 in use. For coverage inside FreeRDP too, build FreeRDP with its `WITH_SANITIZE_ADDRESS` option.
- **Fuzzing:** `fuzz/` has a libFuzzer target for each piece of pure Rust code that server data reaches next to the `unsafe` sites: `clipboard` (text, HTML, DIBs, BMP files, image headers), `file_list` (copied file lists and their names), `regions` (`transom-view-core::video`'s region arithmetic, checked against a bitmap, and the tiles a damage rectangle touches) and `pointer` (the cursor's size and hotspot). `decode` covers the engine helper's protocol. Run one with `cargo +nightly fuzz run regions`, from the repository's root. FreeRDP's own parsers, the pointer image's among them, are fuzzed by OSS-Fuzz.
- **Miri** can't run the FFI.

## Recording the review

Review a tier, or an area within one, in a pull request that adds the reviewer and
date below. File what needs fixing as issues.

| Area | Reviewed by | Date |
|---|---|---|
| (none yet) | | |
