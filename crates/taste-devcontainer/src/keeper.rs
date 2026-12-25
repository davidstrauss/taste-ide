//! **The keeper: the files service for checkouts that live in a VM.**
//!
//! A checkout in a VM cannot be opened from this host — by decision, since
//! a VM shares no filesystem with it (docs/ENVIRONMENTS.md → "The
//! topology"). What the host can do is talk to a process that has the
//! files. The keeper is that process: one container per VM, built from the
//! IDE's own baseline image, mounting the workspace's directory in the
//! guest, running a small node program that answers file requests over
//! its own stdio. The IDE `podman exec`s into it once and multiplexes
//! every request over that one pipe, which is the transport the
//! environment channel already rides and for the same reason: one exec
//! per VM rather than one per read, because an exec through a connection
//! costs about four hundred milliseconds and a file tree has thousands of
//! entries.
//!
//! # Why a container and not the environment's own
//!
//! The environment's container is the project's: it is rebuilt when the
//! config changes, stopped when idle, and gone when the config is broken.
//! The files are none of those things. A keeper that lived in it would
//! lose the editor's view of the checkout on every rebuild. The keeper's
//! container is the IDE's — the baseline image, which is the rung that
//! always works — mounts every checkout of the workspace on that VM, and
//! outlives any environment's container.
//!
//! # Why node
//!
//! The same reason the channel helper is node: the baseline image carries
//! it because every ACP adapter is a node program, so it is the one
//! interpreter a container the IDE starts is guaranteed to have. Nothing
//! is compiled for the guest and nothing is copied into it.
//!
//! # The protocol
//!
//! Frames both ways, `u32be id | u8 kind | u32be len | payload`, like the
//! channel's. Host to keeper: `0` a JSON request, `1` data for an open
//! write, `2` end — a write's last byte, a watch cancelled, a process
//! killed. Keeper to host: `0` done (JSON, final), `1` data — a read's
//! bytes, a process's stdout — `2` an error (JSON `{code, message}`,
//! final), `3` an event (a watch's, not final), `4` a process's stderr.
//! One id per request, chosen by the host; the keeper answers on it and
//! nothing else.
//!
//! # Blocking on purpose
//!
//! [`Keeper`] implements [`taste_core::files::RemoteFiles`], whose methods
//! block; the IDE side is two plain threads (one writing the pipe, one
//! reading it) and no runtime at all, so a caller on a `spawn_blocking`
//! thread, a test, or a GTK-adjacent worker can all use it the same way.
//! The main thread may not — the rule for `std::fs` applies unchanged.

use std::collections::HashMap;
use std::io::{self, Read as _, Write as _};
use std::path::Path;
use std::process::{Child, Command, Stdio};
use std::sync::atomic::{AtomicBool, AtomicU32, Ordering};
use std::sync::{mpsc, Arc};
use std::time::Duration;
use tracing_mutex::stdsync::Mutex;

use anyhow::{bail, Context, Result};
use taste_core::files::{Entry, ExecOutput, Kind, RemoteFiles, Stat};

/// The keeper program. Readable rather than minified: it is small, it is
/// the whole of what runs in the guest on the IDE's behalf, and a person
/// debugging a file that would not save deserves to be able to read it.
///
/// One ordering rule inside it: a request that opens something the next
/// frames feed — `write` — registers it **synchronously**, before any
/// `await`. The host sends the request and its data back to back, and an
/// `await` before the registration would let the data arrive first and be
/// dropped, leaving the request to time out. (It did, once.) An end frame
/// for an id with nothing open is answered with an error for the same
/// reason: silence is a ten-minute wait.
///
/// And one about node itself: a `Writable` never emits `drain` once
/// `end()` has been called, so stdin paused for a write's backpressure is
/// resumed by the end frame's handler, never by waiting for a drain that
/// will not come. Left paused, node found nothing else to wait on and
/// exited — cleanly, with code 0, mid-conversation. An interval that
/// never fires keeps the loop alive whatever else is paused.
///
/// And stdout's `drain` has one listener, `whenDrained`'s, which wakes
/// everything waiting on it: each read and each command's output once
/// added its own, one per 64 KiB that had to wait, and a stall on a busy
/// host passed node's ten and warned of a leak (2026-10-26).
pub const KEEPER: &str = r#"'use strict';
const fs=require('fs'),fsp=fs.promises,path=require('path'),cp=require('child_process');
// Every git the IDE runs here runs none of the repository's commands: its
// .gitattributes are read from the empty tree, every filter driver its
// config defines is a passthrough and every diff driver's textconv the
// identity (gitSafe, below), and its fsmonitor and hooks are off. This
// process reaches every environment's checkout, and a checkout's
// .git/config is its agent's to write; and a filter installed in the dev
// container (nbstripout, at a path only that container has) failed every
// snapshot here, which stopped the folder's sync (2026-10-11). And a blob
// above taste_core::policy::BIG_FILE_THRESHOLD is packed whole, in bounded
// memory, as the agent's git packs it.
const GIT_SAFE={GIT_ATTR_SOURCE:'4b825dc642cb6eb9a060e54bf8d69288fbee4904',GIT_CONFIG_COUNT:'3',GIT_CONFIG_KEY_0:'core.fsmonitor',GIT_CONFIG_VALUE_0:'false',GIT_CONFIG_KEY_1:'core.hooksPath',GIT_CONFIG_VALUE_1:'/dev/null',GIT_CONFIG_KEY_2:'core.bigFileThreshold',GIT_CONFIG_VALUE_2:'32m'};
// GIT_SAFE for a git run in cwd, with the drivers its repository's config
// defines made harmless: GIT_ATTR_SOURCE reaches only .gitattributes, and
// .git/info/attributes, where `nbstripout --install` writes, still names
// them, so the empty tree alone left that snapshot failing (2026-10-11).
// The empty tree is named in the repository's own object format: a SHA-256
// one refuses the SHA-1 name as `bad --attr-source`, which failed every
// snapshot of a SHA-256 checkout and with it the folder's sync (2026-12-06).
const EMPTY_TREE_SHA256='6ef19b41225c5369f1c104d45d8d85efa9b057b53b14b4b9b939dd74decc5321';
function gitSafe(cwd){
  const env=Object.assign({},GIT_SAFE);let n=Number(GIT_SAFE.GIT_CONFIG_COUNT);
  const set=(k,v)=>{env['GIT_CONFIG_KEY_'+n]=k;env['GIT_CONFIG_VALUE_'+n]=v;n++};
  try{
    let dir=cwd,gitdir=null;
    for(let i=0;i<64;i++){
      const dot=path.join(dir,'.git');let st=null;try{st=fs.statSync(dot)}catch{}
      if(st){if(st.isDirectory())gitdir=dot;else{const m=/^gitdir:\s*(.+)$/m.exec(fs.readFileSync(dot,'utf8'));if(m)gitdir=path.resolve(dir,m[1].trim())}break}
      const up=path.dirname(dir);if(up===dir)break;dir=up;
    }
    if(gitdir){
      const configs=[path.join(gitdir,'config')];
      try{configs.push(path.join(path.resolve(gitdir,fs.readFileSync(path.join(gitdir,'commondir'),'utf8').trim()),'config'))}catch{}
      const seen=new Set();
      for(const file of configs){
        let text;try{text=fs.readFileSync(file,'utf8')}catch{continue}
        if(/^\s*objectformat\s*=\s*sha256\s*$/im.test(text))env.GIT_ATTR_SOURCE=EMPTY_TREE_SHA256;
        const re=/^\s*\[\s*(filter|diff)\s*(?:"((?:[^"\\\n]|\\.)*)"|\.([^\]\s]+))\s*\]/gim;let m;
        while((m=re.exec(text))){
          const kind=m[1].toLowerCase(),name=m[2]!==undefined?m[2].replace(/\\(.)/g,'$1'):m[3].toLowerCase(),key=kind+'.'+name;
          if(seen.has(key))continue;seen.add(key);
          if(kind==='filter'){set(key+'.clean','cat');set(key+'.smudge','cat');set(key+'.process','');set(key+'.required','false')}
          else set(key+'.textconv','cat');
        }
      }
    }
  }catch{}
  env.GIT_CONFIG_COUNT=String(n);return env;
}
const out=process.stdout,CHUNK=65536;
const frame=(id,kind,payload)=>{const h=Buffer.alloc(9);h.writeUInt32BE(id,0);h.writeUInt8(kind,4);h.writeUInt32BE(payload.length,5);return out.write(Buffer.concat([h,payload]))};
const json=(id,kind,obj)=>frame(id,kind,Buffer.from(JSON.stringify(obj)));
const done=(id,obj)=>json(id,0,obj||{});
const fail=(id,e)=>json(id,2,{code:(e&&e.code)||'EIO',message:String((e&&e.message)||e)});
const kindOf=(d)=>d.isFile()?'file':d.isDirectory()?'dir':d.isSymbolicLink()?'symlink':'other';
const writes=new Map(),watches=new Map(),procs=new Map();
const stdinResume=()=>{if(process.stdin.isPaused())process.stdin.resume()};
setInterval(()=>{},2147483647);
let drained=[];
out.on('drain',()=>{const waiting=drained;drained=[];for(const wake of waiting)wake()});
const whenDrained=(wake)=>{drained.push(wake)};
const pushFrom=(id,kind,src)=>{src.on('data',d=>{for(let i=0;i<d.length;i+=CHUNK){if(!frame(id,kind,d.subarray(i,Math.min(i+CHUNK,d.length)))&&!src.isPaused()){src.pause();whenDrained(()=>src.resume())}}})};
// A tree is watched a directory at a time. node's own {recursive:true} on
// Linux watches each FILE by its inode, so a file replaced by a rename (this
// keeper's own writes, git's, most editors') is never heard from again; a
// directory's watch names its children whatever happens to them. A
// directory that appears is watched and its contents announced, since they
// may have been made before its watch was; one that goes is let go.
//
// A directory is watched only once its parent is (`add` walks down from the
// root, and `drop` lets a directory's whole subtree go with it), so a path
// that is not watched itself has nothing watched beneath it: `drop` answers
// such a path at once. It is asked about every file a `rename` event names
// — every file made, removed, or renamed — and once scanned every watched
// directory for each, which a build writing in a tree of 17,000 directories
// made a core's work (2026-12-13, docs/spikes/sync-cost.md).
function treeWatch(root,emit,onError){
  const dirs=new Map();
  const under=(rel,name)=>rel?rel+'/'+name:name;
  const drop=(rel)=>{if(!dirs.has(rel))return;for(const [k,v] of dirs){if(k===rel||k.startsWith(rel+'/')){v.w.close();dirs.delete(k)}}};
  const add=(rel,announce)=>{
    const abs=rel?path.join(root,rel):root;
    let st;try{st=fs.lstatSync(abs)}catch(e){if(!rel)throw e;return}
    if(!st.isDirectory())return;
    const had=dirs.get(rel);if(had&&had.ino===st.ino)return;
    if(had)drop(rel);
    let w;try{w=fs.watch(abs,(event,name)=>{if(name==null)return;const child=under(rel,String(name));emit(event,child);if(event==='rename')settle(child)})}catch(e){if(!rel)throw e;return}
    w.on('error',e=>{drop(rel);if(!rel)onError(e)});
    dirs.set(rel,{w,ino:st.ino});
    let ents;try{ents=fs.readdirSync(abs,{withFileTypes:true})}catch{return}
    for(const d of ents){const child=under(rel,d.name);if(announce)emit('rename',child);if(d.isDirectory())add(child,announce)}
  };
  const settle=(rel)=>{let st;try{st=fs.lstatSync(path.join(root,rel))}catch{drop(rel);return}if(st.isDirectory())add(rel,true);else drop(rel)};
  add('',false);
  return {close(){for(const v of dirs.values())v.w.close();dirs.clear()}};
}
async function handle(id,req){
  switch(req.op){
    case 'ping':return done(id,{pong:true});
    case 'stat':{const st=await fsp.lstat(req.path);return done(id,{kind:kindOf(st),size:st.size,mtime_ms:Math.floor(st.mtimeMs),mode:st.mode&0o7777})}
    case 'list':{const ents=await fsp.readdir(req.path,{withFileTypes:true});return done(id,{entries:ents.map(d=>({name:d.name,kind:kindOf(d)}))})}
    case 'read':{const fh=await fsp.open(req.path,'r');try{const buf=Buffer.alloc(CHUNK);for(;;){const {bytesRead}=await fh.read(buf,0,CHUNK,null);if(!bytesRead)break;if(!frame(id,1,Buffer.from(buf.subarray(0,bytesRead))))await new Promise(whenDrained)}}finally{await fh.close()}return done(id,{})}
    // A write over a file keeps that file's mode: a read-only archive's
    // files were written back writable by every sync that touched them
    // (2026-10-11).
    case 'write':{fs.mkdirSync(path.dirname(req.path),{recursive:true});const tmp=req.path+'.taste-part';let mode=req.mode;if(mode==null){try{const st=fs.lstatSync(req.path);mode=st.isFile()?st.mode&0o7777:0o644}catch{mode=0o644}}const stream=fs.createWriteStream(tmp,{mode});stream.on('error',e=>{writes.delete(id);fail(id,e)});writes.set(id,{tmp,dest:req.path,stream});return}
    case 'mkdir':await fsp.mkdir(req.path,{recursive:true});return done(id,{});
    case 'remove':await fsp.rm(req.path,{recursive:!!req.recursive,force:false});return done(id,{});
    case 'rename':await fsp.rename(req.from,req.to);return done(id,{});
    case 'exec':{const child=cp.spawn(req.argv[0],req.argv.slice(1),{cwd:req.cwd,stdio:['ignore','pipe','pipe'],env:Object.assign({},process.env,gitSafe(req.cwd),req.env||{})});procs.set(id,child);pushFrom(id,1,child.stdout);pushFrom(id,4,child.stderr);child.on('error',e=>{procs.delete(id);fail(id,e)});child.on('close',(code,signal)=>{procs.delete(id);done(id,{status:code===null?-1:code,signal:signal||null})});return}
    case 'watch':{const w=treeWatch(req.path,(event,name)=>json(id,3,{event,name}),e=>{watches.delete(id);w.close();fail(id,e)});watches.set(id,w);return}
    default:return fail(id,{code:'EINVAL',message:'unknown op '+req.op});
  }
}
let buf=Buffer.alloc(0);
process.stdin.on('data',d=>{
  buf=Buffer.concat([buf,d]);
  for(;;){
    if(buf.length<9)break;
    const id=buf.readUInt32BE(0),kind=buf.readUInt8(4),len=buf.readUInt32BE(5);
    if(buf.length<9+len)break;
    const payload=Buffer.from(buf.subarray(9,9+len));buf=buf.subarray(9+len);
    if(kind===0){let req;try{req=JSON.parse(payload.toString('utf8'))}catch(e){fail(id,{code:'EINVAL',message:'bad request'});continue}handle(id,req).catch(e=>fail(id,e))}
    else if(kind===1){const w=writes.get(id);if(w&&!w.stream.write(payload)){process.stdin.pause();w.stream.once('drain',stdinResume)}}
    else if(kind===2){
      const w=writes.get(id);if(w){writes.delete(id);stdinResume();w.stream.end(()=>fs.rename(w.tmp,w.dest,e=>e?fail(id,e):done(id,{})));continue}
      const wt=watches.get(id);if(wt){watches.delete(id);wt.close();done(id,{});continue}
      const p=procs.get(id);if(p){p.kill('SIGKILL');continue}
      fail(id,{code:'EINVAL',message:'nothing open on this id'});
    }
  }
});
process.stdin.on('end',()=>process.exit(0));
process.on('uncaughtException',e=>console.error('taste-ide keeper: uncaught',e&&e.stack||e));process.on('unhandledRejection',e=>console.error('taste-ide keeper: unhandled',e&&e.stack||e));
console.error('taste-ide keeper ready');
"#;

/// The keeper's readiness line on stderr.
const READY: &str = "taste-ide keeper ready";
/// How long the keeper gets to say it is ready.
const READY_TIMEOUT: Duration = Duration::from_secs(30);
/// How long one request may take before the caller is told the keeper is
/// not answering. Long, because an `exec` may be a `git push` of a
/// repository or an `rg` over one.
const REQUEST_TIMEOUT: Duration = Duration::from_secs(600);
/// How often a request that may be stopped asks whether it is
/// ([`Keeper::collect_until`]).
const STOP_POLL: Duration = Duration::from_millis(200);
/// Payload per data frame, both ways.
const CHUNK: usize = 64 * 1024;

/// Frames queued for the writer before a sender waits: 2 MiB of chunks.
/// Bounded so a large write's progress is the connection's, and so a big
/// file is not held twice in memory while it drains.
const WRITE_QUEUE: usize = 32;
/// A frame larger than this is a corrupt or hostile stream.
const MAX_FRAME: usize = 1024 * 1024;

const HEADER_LEN: usize = 9;

/// One frame off the keeper's stdout.
#[derive(Debug)]
enum Reply {
    Done(serde_json::Value),
    Data(Vec<u8>),
    Stderr(Vec<u8>),
    Event(serde_json::Value),
    Error { code: String, message: String },
}

fn encode(id: u32, kind: u8, payload: &[u8]) -> Vec<u8> {
    let mut out = Vec::with_capacity(HEADER_LEN + payload.len());
    out.extend_from_slice(&id.to_be_bytes());
    out.push(kind);
    out.extend_from_slice(&(payload.len() as u32).to_be_bytes());
    out.extend_from_slice(payload);
    out
}

/// One frame as decoded off the pipe, borrowing its payload.
struct FrameRef<'a> {
    id: u32,
    kind: u8,
    payload: &'a [u8],
    /// Bytes the frame occupied, header included.
    used: usize,
}

/// Decode one frame from the front of `buf`. `Ok(None)` means "not a
/// whole frame yet".
fn decode(buf: &[u8]) -> Result<Option<FrameRef<'_>>> {
    if buf.len() < HEADER_LEN {
        return Ok(None);
    }
    let id = u32::from_be_bytes([buf[0], buf[1], buf[2], buf[3]]);
    let kind = buf[4];
    let len = u32::from_be_bytes([buf[5], buf[6], buf[7], buf[8]]) as usize;
    if len > MAX_FRAME {
        bail!("keeper frame claims {len} bytes, over the {MAX_FRAME} ceiling");
    }
    if buf.len() < HEADER_LEN + len {
        return Ok(None);
    }
    Ok(Some(FrameRef {
        id,
        kind,
        payload: &buf[HEADER_LEN..HEADER_LEN + len],
        used: HEADER_LEN + len,
    }))
}

/// A live keeper: the process, the pipe, and the requests in flight.
#[derive(Debug)]
pub struct Keeper {
    describe: String,
    writes: Mutex<mpsc::SyncSender<Vec<u8>>>,
    pending: Arc<Mutex<HashMap<u32, mpsc::Sender<Reply>>>>,
    next_id: AtomicU32,
    alive: Arc<AtomicBool>,
    child: Mutex<Child>,
}

impl Drop for Keeper {
    fn drop(&mut self) {
        if let Ok(mut child) = self.child.lock() {
            let _ = child.kill();
            let _ = child.wait();
        }
    }
}

impl Keeper {
    /// Exec the keeper into `container` on `substrate` and wait for it to
    /// say it is ready.
    pub fn in_container(
        substrate: &crate::substrate::Substrate,
        container: &str,
        describe: impl Into<String>,
    ) -> Result<Arc<Self>> {
        // Protected from the out-of-memory killer (`taste_core::oom`):
        // every pane reads the checkout through it.
        let mut args: Vec<String> = vec!["exec".into(), "-i".into(), container.into()];
        args.extend(taste_core::oom::protected([
            "node".into(),
            "-e".into(),
            KEEPER.into(),
        ]));
        let command = substrate.std_command(&args);
        Self::start(command, describe.into())
    }

    /// The keeper program run directly by this machine's `node`, over this
    /// machine's filesystem. What the tests use: the protocol end to end,
    /// with no podman and no VM.
    #[doc(hidden)]
    pub fn local_node_for_tests() -> Result<Arc<Self>> {
        let mut command = Command::new("node");
        command.args(["-e", KEEPER]);
        Self::start(command, "a local node keeper (test)".into())
    }

    /// The keeper as a VM has it: it may write beneath `mounted` and
    /// nowhere else, and inherits nothing of this process's environment
    /// ([`in_the_vm_for_tests`]).
    #[cfg(test)]
    pub(crate) fn in_a_vm_for_tests(mounted: &Path) -> Arc<Self> {
        let mut command = in_the_vm_for_tests("node", mounted);
        command.args(["-e", KEEPER]);
        Self::start(command, "a keeper as a VM has it (test)".into()).expect("the keeper starts")
    }

    fn start(mut command: Command, describe: String) -> Result<Arc<Self>> {
        let mut child = command
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .with_context(|| format!("starting the keeper for {describe}"))?;
        let mut stdin = child.stdin.take().expect("piped");
        let mut stdout = child.stdout.take().expect("piped");
        let stderr = child.stderr.take().expect("piped");

        // Readiness rides stderr, because stdout is frames and nothing
        // else. Everything after the ready line is a diagnostic.
        let (ready_tx, ready_rx) = mpsc::channel::<Result<(), String>>();
        let stderr_describe = describe.clone();
        std::thread::Builder::new()
            .name("taste-keeper-stderr".into())
            .spawn(move || {
                let reader = io::BufReader::new(stderr);
                let mut said = Vec::new();
                let mut ready = false;
                for line in io::BufRead::lines(reader).map_while(Result::ok) {
                    if !ready && line.contains(READY) {
                        ready = true;
                        let _ = ready_tx.send(Ok(()));
                        continue;
                    }
                    if ready {
                        tracing::warn!("keeper ({stderr_describe}): {line}");
                    } else {
                        said.push(line);
                    }
                }
                if !ready {
                    let _ = ready_tx.send(Err(if said.is_empty() {
                        "it said nothing".to_string()
                    } else {
                        said.join("; ")
                    }));
                }
            })
            .context("spawning the keeper's stderr thread")?;
        match ready_rx.recv_timeout(READY_TIMEOUT) {
            Ok(Ok(())) => {}
            Ok(Err(said)) => {
                let _ = child.kill();
                bail!("the keeper for {describe} did not start ({said})");
            }
            Err(_) => {
                let _ = child.kill();
                bail!(
                    "the keeper for {describe} did not say it was ready within {}s",
                    READY_TIMEOUT.as_secs()
                );
            }
        }

        let alive = Arc::new(AtomicBool::new(true));
        let pending: Arc<Mutex<HashMap<u32, mpsc::Sender<Reply>>>> =
            Arc::new(Mutex::new(HashMap::new()));

        // The writer: one thread, so two requests never interleave halves
        // of a frame.
        let (writes_tx, writes_rx) = mpsc::sync_channel::<Vec<u8>>(WRITE_QUEUE);
        std::thread::Builder::new()
            .name("taste-keeper-write".into())
            .spawn(move || {
                for bytes in writes_rx {
                    if stdin.write_all(&bytes).is_err() {
                        break;
                    }
                }
            })
            .context("spawning the keeper's writer thread")?;

        // The reader: frames off stdout, to whoever asked. EOF is the
        // keeper gone, and every waiter finds out at once because its
        // sender is dropped.
        let read_pending = pending.clone();
        let read_alive = alive.clone();
        let read_describe = describe.clone();
        std::thread::Builder::new()
            .name("taste-keeper-read".into())
            .spawn(move || {
                let mut buf: Vec<u8> = Vec::new();
                let mut chunk = vec![0u8; CHUNK];
                loop {
                    let n = match stdout.read(&mut chunk) {
                        Ok(0) | Err(_) => break,
                        Ok(n) => n,
                    };
                    buf.extend_from_slice(&chunk[..n]);
                    loop {
                        let FrameRef {
                            id,
                            kind,
                            payload,
                            used,
                        } = match decode(&buf) {
                            Ok(Some(frame)) => frame,
                            Ok(None) => break,
                            Err(e) => {
                                tracing::error!("keeper ({read_describe}): {e}");
                                read_alive.store(false, Ordering::SeqCst);
                                read_pending.lock().unwrap().clear();
                                return;
                            }
                        };
                        let reply = match kind {
                            0 => Reply::Done(
                                serde_json::from_slice(payload).unwrap_or(serde_json::Value::Null),
                            ),
                            1 => Reply::Data(payload.to_vec()),
                            2 => {
                                let value: serde_json::Value =
                                    serde_json::from_slice(payload).unwrap_or_default();
                                Reply::Error {
                                    code: value["code"].as_str().unwrap_or("EIO").to_string(),
                                    message: value["message"]
                                        .as_str()
                                        .unwrap_or("the keeper reported an error")
                                        .to_string(),
                                }
                            }
                            3 => Reply::Event(
                                serde_json::from_slice(payload).unwrap_or(serde_json::Value::Null),
                            ),
                            4 => Reply::Stderr(payload.to_vec()),
                            other => {
                                tracing::error!(
                                    "keeper ({read_describe}): unknown frame kind {other}"
                                );
                                read_alive.store(false, Ordering::SeqCst);
                                read_pending.lock().unwrap().clear();
                                return;
                            }
                        };
                        let final_frame = matches!(reply, Reply::Done(_) | Reply::Error { .. });
                        buf.drain(..used);
                        let mut pending = read_pending.lock().unwrap();
                        if final_frame {
                            if let Some(tx) = pending.remove(&id) {
                                let _ = tx.send(reply);
                            }
                        } else if let Some(tx) = pending.get(&id) {
                            let _ = tx.send(reply);
                        }
                    }
                }
                read_alive.store(false, Ordering::SeqCst);
                read_pending.lock().unwrap().clear();
            })
            .context("spawning the keeper's reader thread")?;

        Ok(Arc::new(Self {
            describe,
            writes: Mutex::new(writes_tx),
            pending,
            next_id: AtomicU32::new(1),
            alive,
            child: Mutex::new(child),
        }))
    }

    pub fn alive(&self) -> bool {
        self.alive.load(Ordering::SeqCst)
    }

    fn gone(&self) -> io::Error {
        io::Error::new(
            io::ErrorKind::BrokenPipe,
            format!("the keeper for {} is gone", self.describe),
        )
    }

    fn send(&self, bytes: Vec<u8>) -> io::Result<()> {
        if !self.alive() {
            return Err(self.gone());
        }
        self.writes
            .lock()
            .unwrap()
            .send(bytes)
            .map_err(|_| self.gone())
    }

    /// Send a request and return the receiver its frames arrive on.
    fn request(&self, req: serde_json::Value) -> io::Result<(u32, mpsc::Receiver<Reply>)> {
        let id = self.next_id.fetch_add(1, Ordering::SeqCst);
        let (tx, rx) = mpsc::channel();
        self.pending.lock().unwrap().insert(id, tx);
        let payload = serde_json::to_vec(&req).map_err(io::Error::other)?;
        if let Err(e) = self.send(encode(id, 0, &payload)) {
            self.pending.lock().unwrap().remove(&id);
            return Err(e);
        }
        Ok((id, rx))
    }

    /// Drain a request's frames to its final one.
    fn collect(&self, rx: &mpsc::Receiver<Reply>) -> io::Result<(serde_json::Value, ExecOutput)> {
        self.collect_until(rx, None)
    }

    /// [`Self::collect`], for a request that `stop` may end: asked every
    /// [`STOP_POLL`], and once it says so, the request's process is killed
    /// over there and the answer is `Interrupted`. What the keeper says
    /// after that goes nowhere: its receiver is gone.
    fn collect_until(
        &self,
        rx: &mpsc::Receiver<Reply>,
        stop: Option<(u32, &dyn Fn() -> bool)>,
    ) -> io::Result<(serde_json::Value, ExecOutput)> {
        let mut stdout = Vec::new();
        let mut stderr = Vec::new();
        // Since the last frame, as a single wait for one was before.
        let mut quiet_since = std::time::Instant::now();
        loop {
            let left = REQUEST_TIMEOUT.saturating_sub(quiet_since.elapsed());
            let wait = if stop.is_some() {
                left.min(STOP_POLL)
            } else {
                left
            };
            let frame = rx.recv_timeout(wait);
            if frame.is_ok() {
                quiet_since = std::time::Instant::now();
            }
            match frame {
                Ok(Reply::Data(bytes)) => stdout.extend_from_slice(&bytes),
                Ok(Reply::Stderr(bytes)) => stderr.extend_from_slice(&bytes),
                // A watch's event on a request that is not a watch: nothing
                // to do with it but note it. Watches (the tree's, in the
                // batch that moves the primary) drain their own receiver.
                Ok(Reply::Event(event)) => {
                    tracing::trace!("keeper ({}): event {event}", self.describe)
                }
                Ok(Reply::Done(value)) => {
                    let status = value["status"].as_i64().unwrap_or(0) as i32;
                    return Ok((
                        value,
                        ExecOutput {
                            status,
                            stdout,
                            stderr,
                        },
                    ));
                }
                Ok(Reply::Error { code, message }) => return Err(map_error(&code, &message)),
                Err(mpsc::RecvTimeoutError::Timeout)
                    if stop.as_ref().is_some_and(|(_, stop)| stop()) =>
                {
                    if let Some((id, _)) = stop {
                        let _ = self.send(encode(id, 2, &[]));
                    }
                    return Err(io::Error::new(
                        io::ErrorKind::Interrupted,
                        "stopped before it finished",
                    ));
                }
                Err(mpsc::RecvTimeoutError::Timeout) if quiet_since.elapsed() < REQUEST_TIMEOUT => {
                }
                Err(mpsc::RecvTimeoutError::Timeout) => {
                    return Err(io::Error::new(
                        io::ErrorKind::TimedOut,
                        format!(
                            "the keeper for {} did not answer within {}s",
                            self.describe,
                            REQUEST_TIMEOUT.as_secs()
                        ),
                    ))
                }
                Err(mpsc::RecvTimeoutError::Disconnected) => return Err(self.gone()),
            }
        }
    }

    fn call(&self, req: serde_json::Value) -> io::Result<(serde_json::Value, ExecOutput)> {
        let (_, rx) = self.request(req)?;
        self.collect(&rx)
    }

    /// `ping`, for the tests and the hosting probe.
    pub fn ping(&self) -> io::Result<()> {
        let (value, _) = self.call(serde_json::json!({ "op": "ping" }))?;
        if value["pong"] == true {
            Ok(())
        } else {
            Err(io::Error::other("the keeper did not pong"))
        }
    }

    /// Run a program beside the files with extra environment variables —
    /// what `git` over ssh needs for `GIT_SSH_COMMAND`, and what the
    /// [`RemoteFiles::exec`] surface has no room for.
    pub fn exec_with_env(
        &self,
        cwd: &Path,
        argv: &[String],
        env: &[(String, String)],
    ) -> io::Result<ExecOutput> {
        let env: serde_json::Map<String, serde_json::Value> = env
            .iter()
            .map(|(k, v)| (k.clone(), serde_json::Value::String(v.clone())))
            .collect();
        let (_, output) = self.call(serde_json::json!({
            "op": "exec",
            "cwd": cwd,
            "argv": argv,
            "env": env,
        }))?;
        Ok(output)
    }
}

/// A watch on a directory in the keeper's world. Dropping it ends the
/// watch over there.
#[derive(Debug)]
pub struct WatchHandle {
    id: u32,
    keeper: std::sync::Weak<Keeper>,
}

impl Drop for WatchHandle {
    fn drop(&mut self) {
        if let Some(keeper) = self.keeper.upgrade() {
            let _ = keeper.send(encode(self.id, 2, &[]));
        }
    }
}

impl Keeper {
    /// Watch `path` recursively; `on_event` is called with each changed
    /// name, relative to `path`, on a thread of the watch's own. What a
    /// checkout in a VM has instead of inotify. Ends when the handle is
    /// dropped or the keeper is gone.
    pub fn watch(
        self: &Arc<Self>,
        path: &Path,
        on_event: impl Fn(String, String) + Send + 'static,
    ) -> io::Result<WatchHandle> {
        let (id, rx) = self.request(serde_json::json!({ "op": "watch", "path": path }))?;
        std::thread::Builder::new()
            .name("taste-keeper-watch".into())
            .spawn(move || {
                while let Ok(reply) = rx.recv() {
                    match reply {
                        Reply::Event(event) => {
                            if let Some(name) = event["name"].as_str() {
                                let kind = event["event"].as_str().unwrap_or("change");
                                on_event(kind.to_string(), name.to_string());
                            }
                        }
                        Reply::Done(_) | Reply::Error { .. } => break,
                        Reply::Data(_) | Reply::Stderr(_) => {}
                    }
                }
            })?;
        Ok(WatchHandle {
            id,
            keeper: Arc::downgrade(self),
        })
    }
}

/// The keeper's `errno` names, as `io::ErrorKind`s the callers already
/// branch on: `textfile::load` treats `NotFound` as a new file, and must
/// keep doing so for a file in a VM.
fn map_error(code: &str, message: &str) -> io::Error {
    let kind = match code {
        "ENOENT" => io::ErrorKind::NotFound,
        "EEXIST" => io::ErrorKind::AlreadyExists,
        "EACCES" | "EPERM" => io::ErrorKind::PermissionDenied,
        "EINVAL" => io::ErrorKind::InvalidInput,
        "ENOTDIR" => io::ErrorKind::NotADirectory,
        "EISDIR" => io::ErrorKind::IsADirectory,
        "ENOTEMPTY" => io::ErrorKind::DirectoryNotEmpty,
        _ => io::ErrorKind::Other,
    };
    io::Error::new(kind, format!("{message} ({code})"))
}

impl RemoteFiles for Keeper {
    fn describe(&self) -> String {
        self.describe.clone()
    }

    fn stat(&self, path: &Path) -> io::Result<Stat> {
        let (value, _) = self.call(serde_json::json!({ "op": "stat", "path": path }))?;
        Ok(Stat {
            kind: Kind::from_name(value["kind"].as_str().unwrap_or("other")),
            size: value["size"].as_u64().unwrap_or(0),
            mtime_ms: value["mtime_ms"].as_u64().unwrap_or(0),
            mode: value["mode"].as_u64().unwrap_or(0) as u32,
        })
    }

    fn list(&self, path: &Path) -> io::Result<Vec<Entry>> {
        let (value, _) = self.call(serde_json::json!({ "op": "list", "path": path }))?;
        Ok(value["entries"]
            .as_array()
            .map(|entries| {
                entries
                    .iter()
                    .map(|e| Entry {
                        name: e["name"].as_str().unwrap_or_default().to_string(),
                        kind: Kind::from_name(e["kind"].as_str().unwrap_or("other")),
                    })
                    .collect()
            })
            .unwrap_or_default())
    }

    fn read(&self, path: &Path) -> io::Result<Vec<u8>> {
        let (_, output) = self.call(serde_json::json!({ "op": "read", "path": path }))?;
        Ok(output.stdout)
    }

    fn write(&self, path: &Path, bytes: &[u8]) -> io::Result<()> {
        self.write_reporting(path, bytes, &mut |_| {})
    }

    /// Chunk by chunk, each counted once the writer has taken it: the
    /// queue to it is bounded (`WRITE_QUEUE`), so what is counted is near
    /// what has gone down the connection, not what is waiting in memory.
    fn write_reporting(
        &self,
        path: &Path,
        bytes: &[u8],
        sent: &mut dyn FnMut(u64),
    ) -> io::Result<()> {
        let (id, rx) = self.request(serde_json::json!({ "op": "write", "path": path }))?;
        let mut gone = 0u64;
        for chunk in bytes.chunks(CHUNK) {
            self.send(encode(id, 1, chunk))?;
            gone += chunk.len() as u64;
            sent(gone);
        }
        self.send(encode(id, 2, &[]))?;
        self.collect(&rx).map(|_| ())
    }

    fn mkdir_all(&self, path: &Path) -> io::Result<()> {
        self.call(serde_json::json!({ "op": "mkdir", "path": path }))
            .map(|_| ())
    }

    fn remove(&self, path: &Path, recursive: bool) -> io::Result<()> {
        self.call(serde_json::json!({ "op": "remove", "path": path, "recursive": recursive }))
            .map(|_| ())
    }

    fn rename(&self, from: &Path, to: &Path) -> io::Result<()> {
        self.call(serde_json::json!({ "op": "rename", "from": from, "to": to }))
            .map(|_| ())
    }

    fn exec(&self, cwd: &Path, argv: &[String]) -> io::Result<ExecOutput> {
        self.exec_with_env(cwd, argv, &[])
    }

    fn exec_until(
        &self,
        cwd: &Path,
        argv: &[String],
        stop: &dyn Fn() -> bool,
    ) -> io::Result<ExecOutput> {
        let (id, rx) = self.request(serde_json::json!({
            "op": "exec",
            "cwd": cwd,
            "argv": argv,
            "env": {},
        }))?;
        let (_, output) = self.collect_until(&rx, Some((id, stop)))?;
        Ok(output)
    }
}

// --- the keeper's container ------------------------------------------------

/// The keeper container's name in a VM's podman. One per VM, and a VM
/// serves one workspace, so the name needs nothing but the workspace key.
pub fn container_name(workspace_root: &Path) -> String {
    format!(
        "taste-keeper-{}",
        taste_core::environment::workspace_key(workspace_root)
    )
}

/// The keeper container's state (`running`, `exited`, …, or empty when
/// there is none) and the revision it was made at.
fn keeper_state(substrate: &crate::substrate::Substrate, name: &str) -> Result<(String, String)> {
    let state = podman_capture(
        substrate,
        &[
            "ps".into(),
            "-a".into(),
            "--filter".into(),
            format!("name=^{name}$"),
            "--format".into(),
            format!("{{{{.State}}}} {{{{.Label \"{KEEPER_LABEL}\"}}}}"),
        ],
    )?;
    let (state, revision) = state.trim().split_once(' ').unwrap_or((state.trim(), ""));
    Ok((state.to_string(), revision.to_string()))
}

/// Whether the files service's container is running in `substrate` as
/// this build makes it, so a client may connect to it without
/// [`ensure_container`] building, starting, or replacing anything. A
/// question that cannot be put says no.
pub fn is_up(substrate: &crate::substrate::Substrate, workspace_root: &Path) -> bool {
    keeper_state(substrate, &container_name(workspace_root))
        .is_ok_and(|(state, revision)| state == "running" && revision == KEEPER_REVISION)
}

/// Whether [`ensure_container`] will keep a keeper that is already there,
/// running or stopped, rather than make one — and so needs no image. A
/// question that cannot be put says no: the answer decides only what the
/// startup page says before the keeper is ensured.
pub fn will_keep(substrate: &crate::substrate::Substrate, workspace_root: &Path) -> bool {
    keeper_state(substrate, &container_name(workspace_root))
        .is_ok_and(|(state, revision)| !state.is_empty() && revision == KEEPER_REVISION)
}

/// Bring the keeper's container up in a VM's podman: the baseline image
/// built over there if it is not yet, the workspace's guest directory
/// made and mounted, the container running `sleep infinity` for the IDE
/// to exec into. Idempotent; returns the container name.
///
/// Blocking, like everything about the keeper: it is called from the
/// registry's `create`, which runs on a blocking thread, and a live test.
pub fn ensure_container(
    substrate: &crate::substrate::Substrate,
    vm: &crate::provision::Vm,
    workspace_root: &Path,
    on_build_line: &dyn Fn(String),
) -> Result<String> {
    let mount = crate::provision::guest_workspace_dir(workspace_root);
    // The directory in the guest, made as core over ssh: podman refuses a
    // bind whose source is missing, and nothing else of ours is in the
    // guest yet to make it.
    let keys = crate::keys::Keys::for_workspace(workspace_root);
    let (program, args) = keys.ssh_argv(
        vm.ssh,
        [
            "mkdir".to_string(),
            "-p".into(),
            mount.display().to_string(),
        ],
    );
    let made = Command::new(program)
        .args(args)
        .stdin(Stdio::null())
        .output()
        .context("running ssh to make the workspace directory in the guest")?;
    if !made.status.success() {
        bail!(
            "making {} in {}: {}",
            mount.display(),
            vm.domain,
            String::from_utf8_lossy(&made.stderr).trim()
        );
    }

    let name = container_name(workspace_root);
    let (state, revision) = keeper_state(substrate, &name)?;
    let (state, revision) = (state.as_str(), revision.as_str());
    // One made with other options than these is made again: its options
    // are set at `run` and nothing after changes them.
    let state = if !state.is_empty() && revision != KEEPER_REVISION {
        podman_capture(substrate, &["rm".into(), "-f".into(), name.clone()])?;
        ""
    } else {
        state
    };
    match state {
        "running" => return Ok(name),
        "" => {}
        _ => {
            // Exists and is not running: start it rather than recreate it,
            // so its mount and image stay what they were.
            podman_capture(substrate, &["start".into(), name.clone()])?;
            return Ok(name);
        }
    }

    // Only a keeper being made needs the image: one that exists stays on
    // the image it was made from, and is connected to without waiting on a
    // build. A VM whose baseline changed under a running keeper builds the
    // new image after the keeper is connected, out of the startup's way
    // (`EnvironmentRegistry::keeper_for`).
    let config = crate::baseline::ensure_baseline_config()?;
    let key = taste_core::environment::workspace_key(workspace_root);
    let image = crate::image::ensure_image_kept(substrate, &config, &key, on_build_line)?;
    podman_capture(
        substrate,
        &[
            "run".into(),
            "-d".into(),
            "--name".into(),
            name.clone(),
            "--label".into(),
            format!("{}={key}", taste_core::environment::LABEL_WORKSPACE),
            "--label".into(),
            format!("{KEEPER_LABEL}={KEEPER_REVISION}"),
            // Every category, so a file labelled for one container alone
            // is still read here. A file moved into the checkout keeps the
            // private label it was made with — written in a container's
            // /tmp and moved — and the keeper, with categories of its own,
            // was refused it: the snapshot failed on it, and with it the
            // close (2026-10-04, `open("waf/rules/…"): Permission denied`).
            // The low end stays s0, so what the keeper creates carries the
            // shared label every environment container reads.
            "--security-opt".into(),
            "label=level:s0-s0:c0.c1023".into(),
            // core in the guest is uid 1000, and so is the baseline's
            // user: the files the keeper writes are core's, which is what
            // every environment container in the guest expects to find.
            "--userns=keep-id:uid=1000,gid=1000".into(),
            // The shared label, and every environment container in the
            // guest binds its checkout with the same: two containers over
            // one tree cannot each relabel it for themselves.
            "-v".into(),
            format!("{}:{}:z", mount.display(), mount.display()),
            crate::supervisor::KEEP_UP_INIT.into(),
            image,
            "sleep".into(),
            "infinity".into(),
        ],
    )
    .context("starting the keeper container")?;
    Ok(name)
}

/// The label that marks the keeper, and the revision of the options it is
/// started with: bumped when they change, so an existing keeper made with
/// the old ones is made again.
const KEEPER_LABEL: &str = "taste.keeper";
const KEEPER_REVISION: &str = "6";

/// `program` as the files service's container runs it, on this machine: it
/// writes beneath `mounted`, the workspace's directory there, and nowhere
/// else — not `/tmp`, which that container's label refuses it — with none of
/// this process's environment. What runs in the container is tested through
/// this and never plainly: the sync's scripts passed every test for as long
/// as the tests let them write in `/tmp`, and failed on every pass where
/// they run (2026-12-24, docs/SYNC.md → "Tested where it runs").
///
/// A kernel that cannot refuse the writes fails the test: one that could
/// not be run is not one that passed.
#[cfg(test)]
pub(crate) fn in_the_vm_for_tests(program: &str, mounted: &Path) -> Command {
    let mut command = Command::new(program);
    command
        .env_clear()
        .env("PATH", std::env::var_os("PATH").unwrap_or_default())
        .env("HOME", "/home/agent");
    taste_confine::writes_only_beneath(&mut command, &[mounted])
        .expect("the files service's container, stood in for by Landlock");
    command
}

fn podman_capture(substrate: &crate::substrate::Substrate, args: &[String]) -> Result<String> {
    let output = substrate
        .std_command(args)
        .stdin(Stdio::null())
        .output()
        .context("running podman")?;
    if !output.status.success() {
        bail!(
            "podman {}: {}",
            args.first().map(String::as_str).unwrap_or_default(),
            String::from_utf8_lossy(&output.stderr).trim()
        );
    }
    Ok(String::from_utf8_lossy(&output.stdout).trim().to_string())
}

#[cfg(test)]
mod tests {
    use super::*;
    use taste_core::files::Files;

    /// The keeper's git packs big blobs as the agent's does: one ceiling,
    /// spelled in the keeper's JavaScript because it is a string constant.
    #[test]
    fn the_keepers_git_has_the_big_file_threshold() {
        assert!(KEEPER.contains(&format!(
            "GIT_CONFIG_KEY_2:'core.bigFileThreshold',GIT_CONFIG_VALUE_2:'{}'",
            taste_core::policy::BIG_FILE_THRESHOLD
        )));
        assert!(KEEPER.contains("GIT_CONFIG_COUNT:'3'"));
    }

    fn node_present() -> bool {
        Command::new("node")
            .arg("--version")
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .status()
            .is_ok_and(|s| s.success())
    }

    /// Frames survive their own encoding, and a frame that claims the
    /// world is refused before it is allocated.
    #[test]
    fn frames_round_trip_and_oversize_is_refused() {
        let bytes = encode(7, 1, b"hello");
        let frame = decode(&bytes).unwrap().unwrap();
        assert_eq!(
            (frame.id, frame.kind, frame.payload, frame.used),
            (7, 1, &b"hello"[..], bytes.len())
        );
        assert!(decode(&bytes[..5]).unwrap().is_none(), "not a whole header");
        assert!(
            decode(&bytes[..bytes.len() - 1]).unwrap().is_none(),
            "not a whole frame"
        );
        let mut huge = encode(1, 1, &[]);
        huge[5..9].copy_from_slice(&((MAX_FRAME as u32) + 1).to_be_bytes());
        assert!(decode(&huge).is_err());
    }

    /// errno names become the kinds callers branch on.
    #[test]
    fn errno_names_map_to_error_kinds() {
        assert_eq!(map_error("ENOENT", "x").kind(), io::ErrorKind::NotFound);
        assert_eq!(
            map_error("EEXIST", "x").kind(),
            io::ErrorKind::AlreadyExists
        );
        assert_eq!(
            map_error("EACCES", "x").kind(),
            io::ErrorKind::PermissionDenied
        );
        assert_eq!(map_error("EBOGUS", "x").kind(), io::ErrorKind::Other);
        assert!(map_error("ENOENT", "no such file")
            .to_string()
            .contains("ENOENT"));
    }

    /// The whole protocol, against a real node running the keeper program
    /// over a real directory: every op the remote arm has, including a
    /// write larger than one frame, a read of it back, an exec with both
    /// streams and a non-zero status, and the errors a caller branches on.
    #[test]
    fn the_keeper_answers_every_op_over_its_pipe() {
        if !node_present() {
            eprintln!("SKIP: no node on this machine; the keeper program cannot be run");
            return;
        }
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        let keeper = Keeper::local_node_for_tests().expect("the keeper starts");
        keeper.ping().unwrap();
        let files = Files::Remote(keeper.clone());
        assert!(!files.is_local());

        // A write spanning three frames, read back byte for byte, and
        // renamed into place with no part file left behind.
        let big: Vec<u8> = (0..(2 * CHUNK + 1234)).map(|i| (i % 251) as u8).collect();
        files.write(&root.join("deep/er/blob.bin"), &big).unwrap();
        let on_disk = std::fs::read(root.join("deep/er/blob.bin")).unwrap();
        assert_eq!(on_disk.len(), big.len(), "the write landed whole");
        let back = files.read(&root.join("deep/er/blob.bin")).unwrap();
        let first_diff = back.iter().zip(big.iter()).position(|(a, b)| a != b);
        assert!(
            back.len() == big.len() && first_diff.is_none(),
            "read back {} bytes of {}, first difference at {first_diff:?}",
            back.len(),
            big.len()
        );
        assert!(!root.join("deep/er/blob.bin.taste-part").exists());
        let stat = files.stat(&root.join("deep/er/blob.bin")).unwrap();
        assert_eq!(stat.kind, Kind::File);
        assert_eq!(stat.size, big.len() as u64);
        assert!(stat.mtime_ms > 0);

        files.write(&root.join("deep/a.txt"), b"a").unwrap();
        std::os::unix::fs::symlink("a.txt", root.join("deep/link")).unwrap();
        let listed = files.list(&root.join("deep")).unwrap();
        let names: Vec<(&str, Kind)> = listed.iter().map(|e| (e.name.as_str(), e.kind)).collect();
        assert_eq!(
            names,
            vec![
                ("a.txt", Kind::File),
                ("er", Kind::Dir),
                ("link", Kind::Symlink)
            ]
        );
        assert_eq!(
            files.stat(&root.join("deep/link")).unwrap().kind,
            Kind::Symlink
        );

        files.mkdir_all(&root.join("made/here")).unwrap();
        assert!(files.is_dir(&root.join("made/here")));
        files
            .rename(&root.join("deep/a.txt"), &root.join("made/b.txt"))
            .unwrap();
        assert_eq!(files.read_to_string(&root.join("made/b.txt")).unwrap(), "a");
        assert!(
            files.remove(&root.join("made"), false).is_err(),
            "not empty"
        );
        files.remove(&root.join("made"), true).unwrap();
        assert!(!files.exists(&root.join("made")));

        // exec: both streams, the status, and the cwd.
        let out = files
            .exec(
                root,
                &["sh".into(), "-c".into(), "pwd; echo err >&2; exit 4".into()],
            )
            .unwrap();
        assert_eq!(out.status, 4);
        assert_eq!(
            out.stdout_utf8().trim(),
            root.canonicalize().unwrap().display().to_string()
        );
        assert_eq!(out.stderr_utf8(), "err\n");
        let with_env = keeper
            .exec_with_env(
                root,
                &["sh".into(), "-c".into(), "echo $TASTE_TEST".into()],
                &[("TASTE_TEST".into(), "yes".into())],
            )
            .unwrap();
        assert_eq!(with_env.stdout_utf8(), "yes\n");

        // Errors carry their kind, so `load`'s new-file branch works.
        assert_eq!(
            files.read(&root.join("nope")).unwrap_err().kind(),
            io::ErrorKind::NotFound
        );
        assert_eq!(
            files
                .list(&root.join("deep/er/blob.bin"))
                .unwrap_err()
                .kind(),
            io::ErrorKind::NotADirectory
        );
        let missing_program = files
            .exec(root, &["/definitely/not/a/program".into()])
            .unwrap_err();
        assert_eq!(missing_program.kind(), io::ErrorKind::NotFound);

        // Many requests in flight at once come back to the right callers.
        let handles: Vec<_> = (0..16)
            .map(|i| {
                let files = files.clone();
                let path = root.join(format!("many/{i}.txt"));
                std::thread::spawn(move || {
                    files.write(&path, format!("file {i}").as_bytes()).unwrap();
                    files.read_to_string(&path).unwrap()
                })
            })
            .collect();
        for (i, handle) in handles.into_iter().enumerate() {
            assert_eq!(handle.join().unwrap(), format!("file {i}"));
        }
        assert!(keeper.alive());
    }

    /// A watch reports what changes under it, by name, and ends when its
    /// handle is dropped.
    #[test]
    fn a_watch_reports_changes_and_ends_with_its_handle() {
        if !node_present() {
            eprintln!("SKIP: no node on this machine");
            return;
        }
        let dir = tempfile::tempdir().unwrap();
        std::fs::create_dir_all(dir.path().join(".devcontainer")).unwrap();
        let keeper = Keeper::local_node_for_tests().unwrap();
        let (tx, rx) = mpsc::channel::<String>();
        let handle = keeper
            .watch(dir.path(), move |_event, name| {
                let _ = tx.send(name);
            })
            .unwrap();
        // The watch is armed asynchronously over there; give it a moment.
        std::thread::sleep(Duration::from_millis(300));
        std::fs::write(dir.path().join(".devcontainer/devcontainer.json"), "{}").unwrap();
        let deadline = std::time::Instant::now() + Duration::from_secs(10);
        let mut saw = Vec::new();
        while std::time::Instant::now() < deadline {
            if let Ok(name) = rx.recv_timeout(Duration::from_millis(200)) {
                saw.push(name.clone());
                if name.contains("devcontainer.json") {
                    break;
                }
            }
        }
        assert!(
            saw.iter().any(|n| n.contains("devcontainer.json")),
            "the change was reported: {saw:?}"
        );
        drop(handle);
        // The keeper is still there for other requests.
        keeper.ping().unwrap();
    }

    /// A run its caller stops ends at once, killed over there, and the
    /// keeper answers the next request as before.
    #[test]
    fn a_stopped_exec_is_killed_where_it_runs() {
        if !node_present() {
            eprintln!("SKIP: no node on this machine");
            return;
        }
        let dir = tempfile::tempdir().unwrap();
        let pid_file = dir.path().join("pid");
        let keeper = Keeper::local_node_for_tests().unwrap();
        let started = std::time::Instant::now();
        let argv: Vec<String> = [
            "sh",
            "-c",
            &format!("echo $$ > {}; exec sleep 30", pid_file.display()),
        ]
        .iter()
        .map(|s| s.to_string())
        .collect();
        let stop = || pid_file.exists() && started.elapsed() > Duration::from_millis(300);
        let ended = keeper.exec_until(dir.path(), &argv, &stop).unwrap_err();
        assert_eq!(ended.kind(), io::ErrorKind::Interrupted, "{ended}");
        assert!(
            started.elapsed() < Duration::from_secs(10),
            "it ended at once"
        );
        let pid = std::fs::read_to_string(&pid_file).unwrap();
        let proc = std::path::PathBuf::from(format!("/proc/{}", pid.trim()));
        let deadline = std::time::Instant::now() + Duration::from_secs(5);
        while proc.exists() && std::time::Instant::now() < deadline {
            std::thread::sleep(Duration::from_millis(50));
        }
        assert!(!proc.exists(), "the sleep was killed");
        keeper.ping().unwrap();
    }

    /// A file replaced by a rename — how the keeper itself writes, and git,
    /// and most editors — is still heard from the second time and every
    /// time after, and so is a directory made after the watch began. node's
    /// own recursive watch heard the first rename of a file and nothing of
    /// it ever again (2026-10-05, a STYLE.md whose open tab never moved).
    #[test]
    fn a_watch_hears_a_file_replaced_by_rename_every_time() {
        if !node_present() {
            eprintln!("SKIP: no node on this machine");
            return;
        }
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(dir.path().join("STYLE.md"), "a").unwrap();
        let keeper = Keeper::local_node_for_tests().unwrap();
        let (tx, rx) = mpsc::channel::<String>();
        let _handle = keeper
            .watch(dir.path(), move |_event, name| {
                let _ = tx.send(name);
            })
            .unwrap();
        std::thread::sleep(Duration::from_millis(300));
        let heard = |name: &str| {
            let deadline = std::time::Instant::now() + Duration::from_secs(5);
            while std::time::Instant::now() < deadline {
                if rx.recv_timeout(Duration::from_millis(100)).as_deref() == Ok(name) {
                    while rx.recv_timeout(Duration::from_millis(100)).is_ok() {}
                    return true;
                }
            }
            false
        };
        for round in ["b", "c", "d"] {
            let part = dir.path().join("STYLE.md.taste-part");
            std::fs::write(&part, round).unwrap();
            std::fs::rename(&part, dir.path().join("STYLE.md")).unwrap();
            assert!(heard("STYLE.md"), "the rename writing {round:?} was heard");
        }
        std::fs::write(dir.path().join("STYLE.md"), "e").unwrap();
        assert!(
            heard("STYLE.md"),
            "a write in place after the renames was heard"
        );
        std::fs::create_dir(dir.path().join("new")).unwrap();
        std::fs::write(dir.path().join("new/inside.md"), "x").unwrap();
        assert!(
            heard("new/inside.md"),
            "a file in a new directory was heard"
        );
        std::fs::write(dir.path().join("new/inside.md"), "y").unwrap();
        assert!(heard("new/inside.md"), "and so was its next write");
    }

    /// A keeper that dies fails every waiter at once, rather than leaving
    /// them to time out one by one.
    #[test]
    fn a_dead_keeper_fails_its_callers_promptly() {
        if !node_present() {
            eprintln!("SKIP: no node on this machine");
            return;
        }
        let keeper = Keeper::local_node_for_tests().unwrap();
        keeper.child.lock().unwrap().kill().unwrap();
        // The reader sees EOF and marks it dead; give it a moment.
        let deadline = std::time::Instant::now() + Duration::from_secs(5);
        while keeper.alive() && std::time::Instant::now() < deadline {
            std::thread::sleep(Duration::from_millis(20));
        }
        assert!(!keeper.alive());
        let err = keeper.ping().unwrap_err();
        assert_eq!(err.kind(), io::ErrorKind::BrokenPipe, "{err}");
    }

    /// A filter the checkout's config defines, named from
    /// `.git/info/attributes` where the empty-tree attribute source does not
    /// reach and pointing at a program this container lacks, runs on
    /// nothing git does here: the snapshot's `add` succeeds with the file's
    /// own bytes, and `status` answers (2026-10-11: nbstripout's install
    /// stopped the folder's sync this way twice).
    #[test]
    fn a_filter_the_checkout_defines_does_not_run() {
        if !node_present() {
            eprintln!("SKIP: no node on this machine");
            return;
        }
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        let git = |args: &[&str]| {
            let out = Command::new("git")
                .current_dir(root)
                .args(args)
                .output()
                .unwrap();
            assert!(
                out.status.success(),
                "{}",
                String::from_utf8_lossy(&out.stderr)
            );
        };
        git(&["init", "-q"]);
        git(&[
            "config",
            "filter.nbstripout.clean",
            "/nowhere/python -m nbstripout",
        ]);
        git(&["config", "filter.nbstripout.required", "true"]);
        git(&[
            "config",
            "filter.lfs.process",
            "/nowhere/git-lfs filter-process",
        ]);
        git(&["config", "filter.lfs.required", "true"]);
        std::fs::create_dir_all(root.join(".git/info")).unwrap();
        std::fs::write(
            root.join(".git/info/attributes"),
            "*.ipynb filter=nbstripout\n*.bin filter=lfs\n",
        )
        .unwrap();
        std::fs::write(root.join("a.ipynb"), "{\"cells\": [1]}\n").unwrap();
        std::fs::write(root.join("b.bin"), "bytes\n").unwrap();
        let keeper = Keeper::local_node_for_tests().unwrap();
        let run = |script: &str| {
            keeper
                .exec(root, &["sh".into(), "-c".into(), script.into()])
                .unwrap()
        };
        let added = run(
            "GIT_INDEX_FILE=.git/scratch git add -A && GIT_INDEX_FILE=.git/scratch git ls-files -s",
        );
        assert!(added.success(), "{}", added.stderr_utf8());
        let blob = |text: &str| {
            let out = Command::new("git")
                .current_dir(root)
                .args(["hash-object", "--no-filters", "--stdin"])
                .stdin(std::process::Stdio::piped())
                .stdout(std::process::Stdio::piped())
                .spawn()
                .and_then(|mut child| {
                    use std::io::Write;
                    child.stdin.take().unwrap().write_all(text.as_bytes())?;
                    child.wait_with_output()
                })
                .unwrap();
            String::from_utf8_lossy(&out.stdout).trim().to_string()
        };
        assert!(
            added.stdout_utf8().contains(&blob("{\"cells\": [1]}\n")),
            "the file's own bytes: {}",
            added.stdout_utf8()
        );
        let status = run("git status --porcelain");
        assert!(status.success(), "{}", status.stderr_utf8());
    }

    /// A SHA-256 checkout snapshots through the keeper: the attribute
    /// source its git is given is the empty tree in that repository's own
    /// format, where the SHA-1 name had every snapshot refused as `bad
    /// --attr-source`, and the folder's sync with it (2026-12-06).
    #[test]
    fn a_sha256_checkout_snapshots_through_the_keeper() {
        if !node_present() {
            eprintln!("SKIP: no node on this machine");
            return;
        }
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        let out = Command::new("git")
            .current_dir(root)
            .args(["init", "-q", "--object-format=sha256"])
            .output()
            .unwrap();
        assert!(
            out.status.success(),
            "{}",
            String::from_utf8_lossy(&out.stderr)
        );
        std::fs::write(root.join(".gitattributes"), "* text=auto\n").unwrap();
        std::fs::write(root.join("a.txt"), "a\n").unwrap();
        let keeper = Keeper::local_node_for_tests().unwrap();
        let run = |script: &str| {
            keeper
                .exec(root, &["sh".into(), "-c".into(), script.into()])
                .unwrap()
        };
        let tree = run(
            "GIT_INDEX_FILE=.git/scratch git add -A && GIT_INDEX_FILE=.git/scratch git write-tree",
        );
        assert!(tree.success(), "{}", tree.stderr_utf8());
        assert_eq!(
            tree.stdout_utf8().trim().len(),
            64,
            "{}",
            tree.stdout_utf8()
        );
        let status = run("git status --porcelain");
        assert!(status.success(), "{}", status.stderr_utf8());
    }

    /// A write over a file keeps its mode — read-only stays read-only — and
    /// a new file is the usual 0644.
    #[test]
    fn a_write_over_a_file_keeps_its_mode() {
        use std::os::unix::fs::PermissionsExt;
        if !node_present() {
            eprintln!("SKIP: no node on this machine");
            return;
        }
        let dir = tempfile::tempdir().unwrap();
        let kept = dir.path().join("message.eml");
        std::fs::write(&kept, "original\r\n").unwrap();
        std::fs::set_permissions(&kept, std::fs::Permissions::from_mode(0o444)).unwrap();
        let keeper = Keeper::local_node_for_tests().unwrap();
        keeper.write(&kept, b"again\r\n").unwrap();
        assert_eq!(std::fs::read(&kept).unwrap(), b"again\r\n");
        let mode = std::fs::metadata(&kept).unwrap().permissions().mode() & 0o777;
        assert_eq!(mode, 0o444, "{mode:o}");
        let fresh = dir.path().join("new.txt");
        keeper.write(&fresh, b"new").unwrap();
        let mode = std::fs::metadata(&fresh).unwrap().permissions().mode() & 0o777;
        assert_eq!(mode & 0o600, 0o600, "{mode:o}");
    }

    #[test]
    fn the_container_is_named_for_the_workspace() {
        let name = container_name(Path::new("/work/proj"));
        assert!(name.starts_with("taste-keeper-"));
        assert!(!name.contains("/"));
    }
}
