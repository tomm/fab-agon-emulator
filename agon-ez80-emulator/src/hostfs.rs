//! hostfs: MOS's FatFs calls served from a directory on the host.
//!
//! AgonMachine traps the entry points of MOS's FatFs functions (see
//! `mos::MosMap::call_at`) and runs `HostFs::call` in their place. The aim is
//! to give the results that MOS's FatFs (R0.14b with LFN, code page 437,
//! FF_FS_RPATH = 2, FF_FS_LOCK = 0, FF_FS_TINY) gives on a FAT volume, so that
//! programs behave the same on hostfs as on an SD card.
//!
//! - Names are 8-bit CP437 strings on the Agon, and UTF-8 on the host.
//! - An open file or directory is known by a handle that is stored in the
//!   guest's FIL or DIR, in `obj.sclust` (only FatFs reads it), so a FIL or DIR
//!   can be copied or moved, as on FatFs.
//! - As on FatFs, the file pointer and size of an open file live in the guest
//!   FIL (`fptr`, `obj.objsize`), where MOS and programs read them directly
//!   (`f_tell`, `f_size`, `f_eof`).
//! - f_gets, f_putc, f_puts, f_printf and f_findfirst/f_findnext are not
//!   trapped: MOS's own code runs, and calls the trapped f_read, f_write,
//!   f_opendir and f_readdir.

use chrono::{Datelike, Timelike};
use ez80::Machine;
use std::collections::{HashMap, HashSet};
use std::ffi::{OsStr, OsString};
use std::fs::{self, File, Metadata};
use std::io::{self, Read, Seek, SeekFrom, Write};
use std::path::{Path, PathBuf};

// FRESULT
const FR_OK: u32 = 0;
const FR_DISK_ERR: u32 = 1;
const FR_NO_FILE: u32 = 4;
const FR_NO_PATH: u32 = 5;
const FR_INVALID_NAME: u32 = 6;
const FR_DENIED: u32 = 7;
const FR_EXIST: u32 = 8;
const FR_INVALID_OBJECT: u32 = 9;
const FR_INVALID_DRIVE: u32 = 11;
const FR_NOT_ENABLED: u32 = 12;
const FR_NOT_ENOUGH_CORE: u32 = 17;

// f_open mode, and FIL.flag
const FA_READ: u8 = 0x01;
const FA_WRITE: u8 = 0x02;
const FA_CREATE_NEW: u8 = 0x04;
const FA_CREATE_ALWAYS: u8 = 0x08;
const FA_OPEN_ALWAYS: u8 = 0x10;
const FA_SEEKEND: u8 = 0x20; // FA_OPEN_APPEND is FA_OPEN_ALWAYS | FA_SEEKEND
const FA_MODIFIED: u8 = 0x40;

// FILINFO.fattrib
const AM_RDO: u8 = 0x01;
const AM_DIR: u8 = 0x10;
const AM_ARC: u8 = 0x20;

// FFOBJID, FIL, DIR and FILINFO layouts (eZ80: 3-byte pointers, no padding)
const OBJ_SCLUST: u32 = 7; // holds the hostfs handle
const OBJ_OBJSIZE: u32 = 11;
const FIL_FLAG: u32 = 15;
const FIL_ERR: u32 = 16;
const FIL_FPTR: u32 = 17;
const FIL_SIZE: u32 = 36;
const DIR_PAT: u32 = 46; // f_findfirst sets it before calling f_opendir: keep it
const FATFS_CSIZE: u32 = 9; // WORD
const FATFS_FREE_CLST: u32 = 18; // DWORD
const FATFS_CSIZE_VALUE: u16 = 64; // sectors per cluster
const FNO_FSIZE: u32 = 0;
const FNO_FDATE: u32 = 4;
const FNO_FTIME: u32 = 6;
const FNO_FATTRIB: u32 = 8;
const FNO_ALTNAME: u32 = 9;
const FNO_FNAME: u32 = 22;
const FNO_SIZE: u32 = 278;

const MAX_LFN: usize = 255;
const MAX_PATH: usize = 4096;
// Handles carry a tag, so that a stray or zeroed FIL/DIR is not taken for an
// open one.
const HANDLE_TAG: u32 = 0x4800_0000;

/// The FatFs functions hostfs implements.
#[derive(Clone, Copy, Debug)]
pub enum Call {
    Open,
    Close,
    Read,
    Write,
    Lseek,
    Truncate,
    Sync,
    Opendir,
    Closedir,
    Readdir,
    Mkdir,
    Unlink,
    Rename,
    Stat,
    Chdir,
    Getcwd,
    Mount,
    Getlabel,
    Getfree,
}

/// Directory path below the hostfs root, as host names.
type HostPath = Vec<OsString>;

struct OpenFile {
    file: File,
    /// FA_READ / FA_WRITE as opened
    access: u8,
    /// Guest address of the FIL it was last used through
    fil: u32,
}

struct OpenDir {
    /// Entries (host name, FatFs short name for FILINFO.altname), in
    /// directory order
    entries: Vec<(OsString, Vec<u8>)>,
    path: HostPath,
    pos: usize,
    /// Guest address of the DIR it was last used through
    dir: u32,
}

/// An object named by a path.
struct Entry {
    /// Its path; for a dot entry, the path of the directory it links to
    path: HostPath,
    /// The last path segment as given (FatFs's lfnbuf)
    query: Vec<char>,
    meta: Metadata,
    /// It is a "." or ".." entry
    dot: bool,
}

/// Result of following a path (FatFs's follow_path)
enum Lookup {
    /// The path names a directory itself, not an entry in it: "", "/", or a
    /// dot name at the root (FatFs's NS_NONAME)
    Origin(HostPath),
    Found(Entry),
    /// The last segment names nothing in `dir`
    Missing {
        dir: HostPath,
        name: Vec<char>,
    },
}

pub struct HostFs {
    root: PathBuf,
    cwd: HostPath,
    files: HashMap<u32, OpenFile>,
    dirs: HashMap<u32, OpenDir>,
    next_handle: u32,
    /// Guest address of the FATFS that MOS last passed to f_mount (MOS's
    /// global `fs`), which f_getfree returns
    fatfs: Option<u32>,
    pub debug: bool,
}

/// (Cheap, as AgonMachine swaps a HostFs out for each call: give it a root
/// with set_root)
impl Default for HostFs {
    fn default() -> Self {
        HostFs {
            root: PathBuf::new(),
            cwd: vec![],
            files: HashMap::new(),
            dirs: HashMap::new(),
            next_handle: 0,
            fatfs: None,
            debug: false,
        }
    }
}

impl HostFs {
    pub fn set_root(&mut self, root: PathBuf) {
        self.root = root;
    }

    /// Close everything, as a reset does.
    pub fn reset(&mut self) {
        self.files.clear();
        self.dirs.clear();
        self.cwd.clear();
        self.fatfs = None;
    }

    /// Run a FatFs function. `sp` is the guest stack pointer at its entry.
    /// Returns the value for HL.
    pub fn call<M: Machine>(&mut self, call: Call, m: &mut M, sp: u32) -> u32 {
        let a: [u32; 4] = std::array::from_fn(|n| m._peek24(sp + 3 + 3 * n as u32));
        let result = match call {
            Call::Open => self.f_open(m, a[0], a[1], a[2] as u8),
            Call::Close => self.f_close(m, a[0]),
            Call::Read => self.f_read(m, a[0], a[1], a[2], a[3]),
            Call::Write => self.f_write(m, a[0], a[1], a[2], a[3]),
            Call::Lseek => self.f_lseek(m, a[0], peek32(m, sp + 6)),
            Call::Truncate => self.f_truncate(m, a[0]),
            Call::Sync => self.f_sync(m, a[0]),
            Call::Opendir => self.f_opendir(m, a[0], a[1]),
            Call::Closedir => self.f_closedir(m, a[0]),
            Call::Readdir => self.f_readdir(m, a[0], a[1]),
            Call::Mkdir => self.f_mkdir(m, a[0]),
            Call::Unlink => self.f_unlink(m, a[0]),
            Call::Rename => self.f_rename(m, a[0], a[1]),
            Call::Stat => self.f_stat(m, a[0], a[1]),
            Call::Chdir => self.f_chdir(m, a[0]),
            Call::Getcwd => self.f_getcwd(m, a[0], a[1]),
            Call::Mount => self.f_mount(m, a[0], a[1]),
            Call::Getlabel => self.f_getlabel(m, a[0], a[1], a[2]),
            Call::Getfree => self.f_getfree(m, a[0], a[1], a[2]),
        };
        let code = result.err().unwrap_or(FR_OK);
        if self.debug {
            eprintln!(
                "hostfs: {:?}(${:x}, ${:x}, ${:x}, ${:x}) -> {}",
                call, a[0], a[1], a[2], a[3], code
            );
        }
        code
    }

    // ---- files ------------------------------------------------------------

    fn f_open<M: Machine>(&mut self, m: &mut M, fp: u32, path: u32, mode: u8) -> Result<(), u32> {
        if fp == 0 {
            return Err(FR_INVALID_OBJECT);
        }
        // A FIL opened again without being closed: let go of its file
        let old = peek32(m, fp + OBJ_SCLUST);
        if self.files.get(&old).is_some_and(|f| f.fil == fp) {
            self.files.remove(&old);
        }
        let result = self.open_file(m, fp, path, mode & 0x3f);
        if result.is_err() {
            poke32(m, fp + OBJ_SCLUST, 0);
        }
        result
    }

    fn open_file<M: Machine>(
        &mut self,
        m: &mut M,
        fp: u32,
        path: u32,
        mode: u8,
    ) -> Result<(), u32> {
        let path = read_path(m, path)?;
        let mut mode = mode;
        let create = mode & (FA_CREATE_ALWAYS | FA_OPEN_ALWAYS | FA_CREATE_NEW) != 0;
        let file = match self.resolve(strip_drive(&path)?)? {
            Lookup::Origin(_) => return Err(FR_INVALID_NAME),
            Lookup::Found(e) => {
                let read_only = e.meta.permissions().readonly();
                if create {
                    if e.meta.is_dir() || read_only {
                        return Err(FR_DENIED);
                    }
                    if mode & FA_CREATE_NEW != 0 {
                        return Err(FR_EXIST);
                    }
                } else if e.meta.is_dir() {
                    return Err(FR_NO_FILE);
                } else if mode & FA_WRITE != 0 && read_only {
                    return Err(FR_DENIED);
                }
                let truncate = mode & FA_CREATE_ALWAYS != 0;
                // Always readable on the host: access is checked against
                // OpenFile::access, as FatFs checks FIL.flag
                fs::OpenOptions::new()
                    .read(true)
                    .write(truncate || mode & FA_WRITE != 0)
                    .truncate(truncate)
                    .open(self.host_path(&e.path))
                    .map_err(|e| io_error(e, FR_NO_FILE))?
            }
            Lookup::Missing { dir, name } => {
                if !create {
                    return Err(FR_NO_FILE);
                }
                mode |= FA_CREATE_ALWAYS;
                let mut host = self.host_path(&dir);
                host.push(host_name(&name));
                fs::OpenOptions::new()
                    .read(true)
                    .write(true)
                    .create_new(true)
                    .open(host)
                    .map_err(|e| io_error(e, FR_NO_PATH))?
            }
        };
        let size = file
            .metadata()
            .map(|md| md.len().min(u32::MAX as u64) as u32)
            .unwrap_or(0);
        if mode & FA_CREATE_ALWAYS != 0 {
            mode |= FA_MODIFIED;
        }
        let handle = self.new_handle();
        self.files.insert(
            handle,
            OpenFile {
                file,
                access: mode & (FA_READ | FA_WRITE),
                fil: fp,
            },
        );
        memset(m, fp, 0, FIL_SIZE);
        poke32(m, fp + OBJ_SCLUST, handle);
        poke32(m, fp + OBJ_OBJSIZE, size);
        m.poke(fp + FIL_FLAG, mode);
        // FA_OPEN_APPEND moves the pointer to the end once, here
        poke32(
            m,
            fp + FIL_FPTR,
            if mode & FA_SEEKEND != 0 { size } else { 0 },
        );
        Ok(())
    }

    /// FatFs's validate() for a FIL, and its error flag
    fn file_handle<M: Machine>(&mut self, m: &M, fp: u32) -> Result<u32, u32> {
        if fp == 0 {
            return Err(FR_INVALID_OBJECT);
        }
        let handle = peek32(m, fp + OBJ_SCLUST);
        match self.files.get_mut(&handle) {
            Some(f) => f.fil = fp,
            None => return Err(FR_INVALID_OBJECT),
        }
        match m.peek(fp + FIL_ERR) {
            0 => Ok(handle),
            err => Err(err as u32),
        }
    }

    fn f_close<M: Machine>(&mut self, m: &mut M, fp: u32) -> Result<(), u32> {
        if fp == 0 {
            return Err(FR_INVALID_OBJECT);
        }
        let handle = peek32(m, fp + OBJ_SCLUST);
        self.files.remove(&handle).ok_or(FR_INVALID_OBJECT)?;
        poke32(m, fp + OBJ_SCLUST, 0);
        Ok(())
    }

    fn f_sync<M: Machine>(&mut self, m: &mut M, fp: u32) -> Result<(), u32> {
        // Writes go to the host straight away: nothing to flush
        self.file_handle(m, fp).map(|_| ())
    }

    fn f_read<M: Machine>(
        &mut self,
        m: &mut M,
        fp: u32,
        buf: u32,
        btr: u32,
        br: u32,
    ) -> Result<(), u32> {
        if br != 0 {
            m._poke24(br, 0);
        }
        let handle = self.file_handle(m, fp)?;
        let f = self.files.get_mut(&handle).unwrap();
        if f.access & FA_READ == 0 {
            return Err(FR_DENIED);
        }
        let fptr = peek32(m, fp + FIL_FPTR);
        let size = peek32(m, fp + OBJ_OBJSIZE);
        let n = btr.min(size.saturating_sub(fptr));
        let mut data = Vec::with_capacity(n as usize);
        if f.file.seek(SeekFrom::Start(fptr as u64)).is_err()
            || (&f.file).take(n as u64).read_to_end(&mut data).is_err()
        {
            return Err(abort(m, fp));
        }
        for (i, b) in data.iter().enumerate() {
            m.poke(buf.wrapping_add(i as u32), *b);
        }
        poke32(m, fp + FIL_FPTR, fptr + data.len() as u32);
        if br != 0 {
            m._poke24(br, data.len() as u32);
        }
        Ok(())
    }

    fn f_write<M: Machine>(
        &mut self,
        m: &mut M,
        fp: u32,
        buf: u32,
        btw: u32,
        bw: u32,
    ) -> Result<(), u32> {
        if bw != 0 {
            m._poke24(bw, 0);
        }
        let handle = self.file_handle(m, fp)?;
        let f = self.files.get_mut(&handle).unwrap();
        if f.access & FA_WRITE == 0 {
            return Err(FR_DENIED);
        }
        let fptr = peek32(m, fp + FIL_FPTR);
        let n = btw.min(u32::MAX - fptr); // the file size is 32-bit
        let data: Vec<u8> = (0..n).map(|i| m.peek(buf.wrapping_add(i))).collect();
        if f.file.seek(SeekFrom::Start(fptr as u64)).is_err() || f.file.write_all(&data).is_err() {
            return Err(abort(m, fp));
        }
        let fptr = fptr + n;
        poke32(m, fp + FIL_FPTR, fptr);
        if fptr > peek32(m, fp + OBJ_OBJSIZE) {
            poke32(m, fp + OBJ_OBJSIZE, fptr);
        }
        m.poke(fp + FIL_FLAG, m.peek(fp + FIL_FLAG) | FA_MODIFIED);
        if bw != 0 {
            m._poke24(bw, n);
        }
        Ok(())
    }

    fn f_lseek<M: Machine>(&mut self, m: &mut M, fp: u32, ofs: u32) -> Result<(), u32> {
        let handle = self.file_handle(m, fp)?;
        let f = self.files.get_mut(&handle).unwrap();
        let size = peek32(m, fp + OBJ_OBJSIZE);
        let mut ofs = ofs;
        if ofs > size {
            if f.access & FA_WRITE == 0 {
                // A read-only file can't grow: the pointer stops at the end
                ofs = size;
            } else {
                // Seeking past the end of a writable file extends it
                let host_len = match f.file.metadata() {
                    Ok(md) => md.len(),
                    Err(_) => return Err(abort(m, fp)),
                };
                if host_len < ofs as u64 && f.file.set_len(ofs as u64).is_err() {
                    return Err(abort(m, fp));
                }
                poke32(m, fp + OBJ_OBJSIZE, ofs);
                m.poke(fp + FIL_FLAG, m.peek(fp + FIL_FLAG) | FA_MODIFIED);
            }
        }
        poke32(m, fp + FIL_FPTR, ofs);
        Ok(())
    }

    fn f_truncate<M: Machine>(&mut self, m: &mut M, fp: u32) -> Result<(), u32> {
        let handle = self.file_handle(m, fp)?;
        let f = self.files.get_mut(&handle).unwrap();
        if f.access & FA_WRITE == 0 {
            return Err(FR_DENIED);
        }
        let fptr = peek32(m, fp + FIL_FPTR);
        if fptr < peek32(m, fp + OBJ_OBJSIZE) {
            if f.file.set_len(fptr as u64).is_err() {
                return Err(abort(m, fp));
            }
            poke32(m, fp + OBJ_OBJSIZE, fptr);
            m.poke(fp + FIL_FLAG, m.peek(fp + FIL_FLAG) | FA_MODIFIED);
        }
        Ok(())
    }

    // ---- directories ------------------------------------------------------

    fn f_opendir<M: Machine>(&mut self, m: &mut M, dp: u32, path: u32) -> Result<(), u32> {
        if dp == 0 {
            return Err(FR_INVALID_OBJECT);
        }
        let old = peek32(m, dp + OBJ_SCLUST);
        if self.dirs.get(&old).is_some_and(|d| d.dir == dp) {
            self.dirs.remove(&old);
        }
        let result = self.open_dir(m, dp, path);
        if result.is_err() {
            poke32(m, dp + OBJ_SCLUST, 0);
        }
        result
    }

    fn open_dir<M: Machine>(&mut self, m: &mut M, dp: u32, path: u32) -> Result<(), u32> {
        let path = read_path(m, path)?;
        let dir = match self.resolve(strip_drive(&path)?)? {
            Lookup::Origin(dir) => dir,
            Lookup::Found(e) if e.meta.is_dir() => e.path,
            _ => return Err(FR_NO_PATH),
        };
        let names = self.list_dir(&dir)?;
        let alt_names = alt_names(&names);
        let handle = self.new_handle();
        self.dirs.insert(
            handle,
            OpenDir {
                entries: names.into_iter().zip(alt_names).collect(),
                path: dir,
                pos: 0,
                dir: dp,
            },
        );
        memset(m, dp, 0, DIR_PAT);
        poke32(m, dp + OBJ_SCLUST, handle);
        Ok(())
    }

    fn dir_handle<M: Machine>(&mut self, m: &M, dp: u32) -> Result<u32, u32> {
        if dp == 0 {
            return Err(FR_INVALID_OBJECT);
        }
        let handle = peek32(m, dp + OBJ_SCLUST);
        let d = self.dirs.get_mut(&handle).ok_or(FR_INVALID_OBJECT)?;
        d.dir = dp;
        Ok(handle)
    }

    fn f_closedir<M: Machine>(&mut self, m: &mut M, dp: u32) -> Result<(), u32> {
        let handle = self.dir_handle(m, dp)?;
        self.dirs.remove(&handle);
        poke32(m, dp + OBJ_SCLUST, 0);
        Ok(())
    }

    fn f_readdir<M: Machine>(&mut self, m: &mut M, dp: u32, fno: u32) -> Result<(), u32> {
        let handle = self.dir_handle(m, dp)?;
        let root = self.root.clone();
        let d = self.dirs.get_mut(&handle).unwrap();
        if fno == 0 {
            d.pos = 0; // rewind
            return Ok(());
        }
        // Entries removed since f_opendir are skipped
        while d.pos < d.entries.len() {
            let i = d.pos;
            d.pos += 1;
            let (name, alt_name) = &d.entries[i];
            let mut host = root.clone();
            host.extend(&d.path);
            host.push(name);
            if let Ok(meta) = fs::metadata(&host) {
                write_filinfo(m, fno, &guest_name(name), alt_name, &meta);
                return Ok(());
            }
        }
        m.poke(fno + FNO_FNAME, 0); // end of directory
        Ok(())
    }

    // ---- names ------------------------------------------------------------

    fn f_stat<M: Machine>(&mut self, m: &mut M, path: u32, fno: u32) -> Result<(), u32> {
        let path = read_path(m, path)?;
        let e = match self.resolve(strip_drive(&path)?)? {
            Lookup::Origin(_) => return Err(FR_INVALID_NAME),
            Lookup::Missing { .. } => return Err(FR_NO_FILE),
            Lookup::Found(e) => e,
        };
        if fno == 0 {
            return Ok(());
        }
        let (fname, alt_name) = if e.dot {
            (to_cp437(&e.query), vec![])
        } else {
            let stored = e.path.last().unwrap();
            let stored_chars = name_chars(stored);
            // FatFs's f_stat gives a long name in the case it was asked for
            // (from its LFN buffer); a short name as stored.
            let fname = if make_sfn(&stored_chars).lfn {
                to_cp437(&e.query)
            } else {
                to_cp437(&stored_chars)
            };
            (fname, self.alt_name_of(&e.path))
        };
        write_filinfo(m, fno, &fname, &alt_name, &e.meta);
        Ok(())
    }

    fn f_mkdir<M: Machine>(&mut self, m: &mut M, path: u32) -> Result<(), u32> {
        let path = read_path(m, path)?;
        match self.resolve(strip_drive(&path)?)? {
            Lookup::Missing { dir, name } => {
                let mut host = self.host_path(&dir);
                host.push(host_name(&name));
                fs::create_dir(host).map_err(|e| io_error(e, FR_NO_PATH))
            }
            _ => Err(FR_EXIST),
        }
    }

    fn f_unlink<M: Machine>(&mut self, m: &mut M, path: u32) -> Result<(), u32> {
        let path = read_path(m, path)?;
        let e = match self.resolve(strip_drive(&path)?)? {
            Lookup::Origin(_) => return Err(FR_INVALID_NAME),
            Lookup::Missing { .. } => return Err(FR_NO_FILE),
            Lookup::Found(e) if e.dot => return Err(FR_INVALID_NAME),
            Lookup::Found(e) => e,
        };
        if e.meta.permissions().readonly() {
            return Err(FR_DENIED);
        }
        let host = self.host_path(&e.path);
        if e.meta.is_dir() {
            if e.path == self.cwd {
                return Err(FR_DENIED);
            }
            let mut contents = fs::read_dir(&host).map_err(|e| io_error(e, FR_NO_FILE))?;
            if contents.next().is_some() {
                return Err(FR_DENIED);
            }
            fs::remove_dir(&host).map_err(|e| io_error(e, FR_NO_FILE))
        } else {
            fs::remove_file(&host).map_err(|e| io_error(e, FR_NO_FILE))
        }
    }

    fn f_rename<M: Machine>(&mut self, m: &mut M, old: u32, new: u32) -> Result<(), u32> {
        let new = read_path(m, new).map_err(|_| FR_INVALID_NAME)?;
        // FatFs drops a valid drive prefix from the new name, and keeps an
        // invalid one (which then fails as a name)
        let new = strip_drive(&new).unwrap_or(&new);
        let old = read_path(m, old)?;
        let src = match self.resolve(strip_drive(&old)?)? {
            Lookup::Origin(_) => return Err(FR_INVALID_NAME),
            Lookup::Missing { .. } => return Err(FR_NO_FILE),
            Lookup::Found(e) if e.dot => return Err(FR_INVALID_NAME),
            Lookup::Found(e) => e,
        };
        let dest: HostPath = match self.resolve(new)? {
            // The same object under another name (or case)
            Lookup::Found(e) if !e.dot && e.path == src.path => {
                let mut dest = e.path;
                dest.pop();
                dest.push(host_name(&e.query));
                dest
            }
            Lookup::Missing { mut dir, name } => {
                dir.push(host_name(&name));
                dir
            }
            _ => return Err(FR_EXIST),
        };
        fs::rename(self.host_path(&src.path), self.host_path(&dest)).map_err(|e| {
            match e.kind() {
                // e.g. a directory moved into itself
                io::ErrorKind::InvalidInput => FR_DENIED,
                _ => io_error(e, FR_NO_PATH),
            }
        })?;
        // FatFs's current directory is a cluster: it follows the move
        if src.meta.is_dir() && self.cwd.starts_with(&src.path) {
            let rest = self.cwd.split_off(src.path.len());
            self.cwd = dest;
            self.cwd.extend(rest);
        }
        Ok(())
    }

    fn f_chdir<M: Machine>(&mut self, m: &mut M, path: u32) -> Result<(), u32> {
        let path = read_path(m, path)?;
        self.cwd = match self.resolve(strip_drive(&path)?)? {
            Lookup::Origin(dir) => dir,
            Lookup::Found(e) if e.meta.is_dir() => e.path,
            _ => return Err(FR_NO_PATH),
        };
        Ok(())
    }

    fn f_getcwd<M: Machine>(&mut self, m: &mut M, buf: u32, len: u32) -> Result<(), u32> {
        let mut cwd = vec![];
        for name in &self.cwd {
            cwd.push(b'/');
            cwd.extend(guest_name(name));
        }
        if cwd.is_empty() {
            cwd.push(b'/');
        }
        m.poke(buf, 0);
        // (FatFs also accepts len == cwd.len(), and then writes the NUL past
        // the end of the buffer)
        if cwd.len() + 1 > len as usize {
            return Err(FR_NOT_ENOUGH_CORE);
        }
        cwd.push(0);
        memcpy(m, buf, &cwd);
        Ok(())
    }

    // ---- volume -----------------------------------------------------------

    fn f_mount<M: Machine>(&mut self, m: &mut M, fatfs: u32, path: u32) -> Result<(), u32> {
        let path = read_path(m, path)?;
        strip_drive(&path)?;
        // A new mount invalidates all open objects, and starts at the root
        self.reset();
        // The FATFS is the volume's work area. hostfs doesn't use it, except
        // to return it from f_getfree; a NULL one unmounts.
        self.fatfs = (fatfs != 0).then_some(fatfs);
        Ok(())
    }

    fn f_getlabel<M: Machine>(
        &mut self,
        m: &mut M,
        path: u32,
        label: u32,
        vsn: u32,
    ) -> Result<(), u32> {
        let path = read_path(m, path)?;
        strip_drive(&path)?;
        if label != 0 {
            memcpy(m, label, b"hostfs\0");
        }
        if vsn != 0 {
            poke32(m, vsn, 0);
        }
        Ok(())
    }

    fn f_getfree<M: Machine>(
        &mut self,
        m: &mut M,
        path: u32,
        nclst: u32,
        fatfs: u32,
    ) -> Result<(), u32> {
        let path = read_path(m, path)?;
        strip_drive(&path)?;
        let fs = self.fatfs.ok_or(FR_NOT_ENABLED)?;
        // Free space in 32 KiB clusters; FAT32 counts at most 0x0FFFFFF5 - 2
        let clusters =
            (free_bytes(&self.root) / (FATFS_CSIZE_VALUE as u64 * 512)).min(0x0fff_fff3) as u32;
        // As FatFs: the cluster size is in the FATFS (MOS's ffs_getfree reads
        // it from there), and f_getfree updates free_clst
        memcpy(m, fs + FATFS_CSIZE, &FATFS_CSIZE_VALUE.to_le_bytes());
        poke32(m, fs + FATFS_FREE_CLST, clusters);
        if nclst != 0 {
            poke32(m, nclst, clusters);
        }
        if fatfs != 0 {
            m._poke24(fatfs, fs);
        }
        Ok(())
    }

    // ---- paths ------------------------------------------------------------

    fn host_path(&self, path: &[OsString]) -> PathBuf {
        let mut host = self.root.clone();
        host.extend(path);
        host
    }

    fn new_handle(&mut self) -> u32 {
        loop {
            self.next_handle = (self.next_handle + 1) & 0x00ff_ffff;
            let handle = HANDLE_TAG | self.next_handle;
            if self.next_handle != 0
                && !self.files.contains_key(&handle)
                && !self.dirs.contains_key(&handle)
            {
                return handle;
            }
        }
    }

    /// FatFs's follow_path: segments are taken one at a time, so an error in
    /// a later segment is only seen once the earlier ones are found.
    fn resolve(&self, p: &[u8]) -> Result<Lookup, u32> {
        let mut pos = 0;
        let mut dir = if p.first().is_some_and(|&b| is_separator(b)) {
            while pos < p.len() && is_separator(p[pos]) {
                pos += 1;
            }
            vec![]
        } else {
            self.cwd.clone()
        };
        if pos >= p.len() {
            return Ok(Lookup::Origin(dir));
        }
        loop {
            let (name, dot, last) = next_segment(p, &mut pos)?;
            if dot {
                if dir.is_empty() {
                    // The root directory has no dot entries: stay there
                    if last {
                        return Ok(Lookup::Origin(dir));
                    }
                    continue;
                }
                let mut target = dir.clone();
                if name.len() == 2 {
                    target.pop();
                }
                if last {
                    let meta = fs::metadata(self.host_path(&target)).map_err(|_| FR_NO_PATH)?;
                    return Ok(Lookup::Found(Entry {
                        path: target,
                        query: name,
                        meta,
                        dot: true,
                    }));
                }
                dir = target;
                continue;
            }
            match self.find_entry(&dir, &name)? {
                None if last => return Ok(Lookup::Missing { dir, name }),
                None => return Err(FR_NO_PATH),
                Some((found, meta)) => {
                    if last {
                        dir.push(found);
                        return Ok(Lookup::Found(Entry {
                            path: dir,
                            query: name,
                            meta,
                            dot: false,
                        }));
                    }
                    if !meta.is_dir() {
                        return Err(FR_NO_PATH);
                    }
                    dir.push(found);
                }
            }
        }
    }

    /// FatFs's dir_find: a name matches an entry's long name ignoring case,
    /// or its short name (such as "ALONGN~1.TXT").
    fn find_entry(
        &self,
        dir: &HostPath,
        query: &[char],
    ) -> Result<Option<(OsString, Metadata)>, u32> {
        let host = self.host_path(dir);
        let mut other_case = vec![];
        for entry in fs::read_dir(&host).map_err(|e| io_error(e, FR_NO_PATH))? {
            let name = entry.map_err(|_| FR_DISK_ERR)?.file_name();
            let chars = name_chars(&name);
            if chars == query {
                if let Ok(meta) = fs::metadata(host.join(&name)) {
                    return Ok(Some((name, meta)));
                }
            } else if eq_ignore_case(&chars, query) {
                other_case.push(name);
            }
        }
        // (the host may have names that differ only in case: take the
        // oldest, as FatFs would find the first)
        for name in sort_by_creation(&host, other_case) {
            if let Ok(meta) = fs::metadata(host.join(&name)) {
                return Ok(Some((name, meta)));
            }
        }
        let wanted = make_sfn(query);
        if !wanted.loss {
            let names = self.list_dir(dir)?;
            let short_names = short_names(&names);
            for (name, (_, sfn)) in names.into_iter().zip(short_names) {
                if sfn == wanted.basis {
                    if let Ok(meta) = fs::metadata(host.join(&name)) {
                        return Ok(Some((name, meta)));
                    }
                }
            }
        }
        Ok(None)
    }

    /// Directory entries in FatFs order. FatFs lists entries in the order of
    /// their slots, which is creation order in a directory that has never
    /// had anything deleted from it. Hosts have no such order: use creation
    /// time where the host has it.
    fn list_dir(&self, dir: &HostPath) -> Result<Vec<OsString>, u32> {
        let host = self.host_path(dir);
        let names = fs::read_dir(&host)
            .map_err(|e| io_error(e, FR_NO_PATH))?
            .filter_map(|entry| entry.ok().map(|entry| entry.file_name()))
            .collect();
        Ok(sort_by_creation(&host, names))
    }

    fn alt_name_of(&self, path: &HostPath) -> Vec<u8> {
        let (name, dir) = path.split_last().unwrap();
        let Ok(names) = self.list_dir(&dir.to_vec()) else {
            return vec![];
        };
        let index = names.iter().position(|n| n == name);
        index
            .map(|i| alt_names(&names).swap_remove(i))
            .unwrap_or_default()
    }
}

fn sort_by_creation(dir: &Path, names: Vec<OsString>) -> Vec<OsString> {
    let mut keyed: Vec<_> = names
        .into_iter()
        .map(|name| {
            let created = fs::symlink_metadata(dir.join(&name))
                .and_then(|md| md.created())
                .ok();
            (created, name)
        })
        .collect();
    keyed.sort();
    keyed.into_iter().map(|(_, name)| name).collect()
}

fn io_error(e: io::Error, not_found: u32) -> u32 {
    match e.kind() {
        io::ErrorKind::NotFound => not_found,
        io::ErrorKind::NotADirectory => FR_NO_PATH,
        io::ErrorKind::PermissionDenied => FR_DENIED,
        io::ErrorKind::AlreadyExists => FR_EXIST,
        io::ErrorKind::DirectoryNotEmpty => FR_DENIED,
        _ => FR_DISK_ERR,
    }
}

/// FatFs's ABORT: a host I/O error sets the FIL's error flag, and later calls
/// on it fail
fn abort<M: Machine>(m: &mut M, fp: u32) -> u32 {
    m.poke(fp + FIL_ERR, FR_DISK_ERR as u8);
    FR_DISK_ERR
}

#[cfg(unix)]
fn free_bytes(path: &Path) -> u64 {
    use std::os::unix::ffi::OsStrExt;
    let Ok(cpath) = std::ffi::CString::new(path.as_os_str().as_bytes()) else {
        return 0;
    };
    let mut st: libc::statvfs = unsafe { std::mem::zeroed() };
    if unsafe { libc::statvfs(cpath.as_ptr(), &mut st) } != 0 {
        return 0;
    }
    (st.f_bavail as u64).saturating_mul(st.f_frsize as u64)
}

#[cfg(not(unix))]
fn free_bytes(_path: &Path) -> u64 {
    1 << 30
}

// ---- path strings ---------------------------------------------------------

fn is_separator(b: u8) -> bool {
    b == b'/' || b == b'\\'
}

/// A path from guest memory, up to the first control character, as FatFs
/// reads it. A NULL path is FR_INVALID_DRIVE (FatFs's get_ldnumber).
fn read_path<M: Machine>(m: &M, addr: u32) -> Result<Vec<u8>, u32> {
    if addr == 0 {
        return Err(FR_INVALID_DRIVE);
    }
    let mut path = vec![];
    let mut a = addr;
    while path.len() < MAX_PATH {
        let b = m.peek(a);
        if b < b' ' {
            break;
        }
        path.push(b);
        a = (a + 1) & 0xff_ffff;
    }
    Ok(path)
}

/// FatFs's get_ldnumber: "0:" is the only drive; any other use of ':' is
/// FR_INVALID_DRIVE.
fn strip_drive(p: &[u8]) -> Result<&[u8], u32> {
    match p.iter().position(|&b| b == b':') {
        None => Ok(p),
        Some(1) if p[0] == b'0' => Ok(&p[2..]),
        Some(_) => Err(FR_INVALID_DRIVE),
    }
}

/// FatFs's create_name: the path segment at `pos`, and whether it is a dot
/// name and the last segment. Moves `pos` to the next segment.
fn next_segment(p: &[u8], pos: &mut usize) -> Result<(Vec<char>, bool, bool), u32> {
    let mut name = vec![];
    let mut i = *pos;
    while i < p.len() && !is_separator(p[i]) {
        let c = cp437_to_char(p[i]);
        if "*:<>|\"?\x7f".contains(c) || name.len() >= MAX_LFN {
            return Err(FR_INVALID_NAME);
        }
        name.push(c);
        i += 1;
    }
    while i < p.len() && is_separator(p[i]) {
        i += 1;
    }
    *pos = i;
    let last = i >= p.len();
    if name == ['.'] || name == ['.', '.'] {
        return Ok((name, true, last));
    }
    // Trailing dots and spaces are dropped
    while matches!(name.last(), Some(' ') | Some('.')) {
        name.pop();
    }
    if name.is_empty() {
        return Err(FR_INVALID_NAME);
    }
    Ok((name, false, last))
}

fn eq_ignore_case(a: &[char], b: &[char]) -> bool {
    fn upper(c: char) -> char {
        let mut u = c.to_uppercase();
        match (u.next(), u.next()) {
            (Some(u), None) => u,
            _ => c,
        }
    }
    a.len() == b.len()
        && a.iter()
            .zip(b)
            .all(|(&x, &y)| x == y || upper(x) == upper(y))
}

// ---- names: CP437 on the Agon, Unicode on the host -------------------------

const CP437: [char; 128] = [
    'Ç', 'ü', 'é', 'â', 'ä', 'à', 'å', 'ç', 'ê', 'ë', 'è', 'ï', 'î', 'ì', 'Ä', 'Å', //
    'É', 'æ', 'Æ', 'ô', 'ö', 'ò', 'û', 'ù', 'ÿ', 'Ö', 'Ü', '¢', '£', '¥', '₧', 'ƒ', //
    'á', 'í', 'ó', 'ú', 'ñ', 'Ñ', 'ª', 'º', '¿', '⌐', '¬', '½', '¼', '¡', '«', '»', //
    '░', '▒', '▓', '│', '┤', '╡', '╢', '╖', '╕', '╣', '║', '╗', '╝', '╜', '╛', '┐', //
    '└', '┴', '┬', '├', '─', '┼', '╞', '╟', '╚', '╔', '╩', '╦', '╠', '═', '╬', '╧', //
    '╨', '╤', '╥', '╙', '╘', '╒', '╓', '╫', '╪', '┘', '┌', '█', '▄', '▌', '▐', '▀', //
    'α', 'ß', 'Γ', 'π', 'Σ', 'σ', 'µ', 'τ', 'Φ', 'Θ', 'Ω', 'δ', '∞', 'φ', 'ε', '∩', //
    '≡', '±', '≥', '≤', '⌠', '⌡', '÷', '≈', '°', '∙', '·', '√', 'ⁿ', '²', '■', '\u{a0}',
];

/// FatFs's ExCvt for CP437: upper case of the extended characters, for short
/// names
const CP437_UPPER: [u8; 128] = [
    0x80, 0x9A, 0x45, 0x41, 0x8E, 0x41, 0x8F, 0x80, 0x45, 0x45, 0x45, 0x49, 0x49, 0x49, 0x8E,
    0x8F, //
    0x90, 0x92, 0x92, 0x4F, 0x99, 0x4F, 0x55, 0x55, 0x59, 0x99, 0x9A, 0x9B, 0x9C, 0x9D, 0x9E,
    0x9F, //
    0x41, 0x49, 0x4F, 0x55, 0xA5, 0xA5, 0xA6, 0xA7, 0xA8, 0xA9, 0xAA, 0xAB, 0xAC, 0xAD, 0xAE,
    0xAF, //
    0xB0, 0xB1, 0xB2, 0xB3, 0xB4, 0xB5, 0xB6, 0xB7, 0xB8, 0xB9, 0xBA, 0xBB, 0xBC, 0xBD, 0xBE,
    0xBF, //
    0xC0, 0xC1, 0xC2, 0xC3, 0xC4, 0xC5, 0xC6, 0xC7, 0xC8, 0xC9, 0xCA, 0xCB, 0xCC, 0xCD, 0xCE,
    0xCF, //
    0xD0, 0xD1, 0xD2, 0xD3, 0xD4, 0xD5, 0xD6, 0xD7, 0xD8, 0xD9, 0xDA, 0xDB, 0xDC, 0xDD, 0xDE,
    0xDF, //
    0xE0, 0xE1, 0xE2, 0xE3, 0xE4, 0xE5, 0xE6, 0xE7, 0xE8, 0xE9, 0xEA, 0xEB, 0xEC, 0xED, 0xEE,
    0xEF, //
    0xF0, 0xF1, 0xF2, 0xF3, 0xF4, 0xF5, 0xF6, 0xF7, 0xF8, 0xF9, 0xFA, 0xFB, 0xFC, 0xFD, 0xFE, 0xFF,
];

fn cp437_to_char(b: u8) -> char {
    if b < 0x80 {
        b as char
    } else {
        CP437[(b - 0x80) as usize]
    }
}

fn char_to_cp437(c: char) -> Option<u8> {
    if (c as u32) < 0x80 {
        Some(c as u8)
    } else {
        CP437.iter().position(|&x| x == c).map(|i| 0x80 + i as u8)
    }
}

/// A host name as characters (U+FFFD for bytes that aren't UTF-8)
fn name_chars(name: &OsStr) -> Vec<char> {
    name.to_string_lossy().chars().collect()
}

/// Characters as a guest (CP437) string; '?' for what CP437 lacks, as FatFs
/// does for a long name it can't convert
fn to_cp437(chars: &[char]) -> Vec<u8> {
    chars
        .iter()
        .map(|&c| match char_to_cp437(c) {
            Some(b) if b >= b' ' => b,
            _ => b'?',
        })
        .collect()
}

fn guest_name(name: &OsStr) -> Vec<u8> {
    to_cp437(&name_chars(name))
}

fn host_name(chars: &[char]) -> OsString {
    chars.iter().collect::<String>().into()
}

// ---- short (8.3) names ----------------------------------------------------

/// The short name FatFs's create_name makes from a long name
#[derive(Clone, Copy)]
struct Sfn {
    /// Name in directory form (8 + 3, space padded), before any numeric tail
    basis: [u8; 11],
    /// The long name doesn't fit: a numeric tail (~1) is needed
    loss: bool,
    /// The long name needs an LFN entry
    lfn: bool,
    /// NT flags: lower case body (0x08) / extension (0x10)
    nt: u8,
}

fn make_sfn(lfn: &[char]) -> Sfn {
    let at = |i: usize| lfn.get(i).copied().unwrap_or('\0');
    let (mut loss, mut need_lfn) = (false, false);
    let mut si = 0;
    while at(si) == ' ' {
        si += 1;
    }
    if si > 0 || at(si) == '.' {
        loss = true;
        need_lfn = true;
    }
    let mut di = lfn.len();
    while di > 0 && lfn[di - 1] != '.' {
        di -= 1;
    }
    let mut sfn = [b' '; 11];
    let (mut i, mut ni, mut b) = (0usize, 8usize, 0u8);
    loop {
        let wc = at(si);
        si += 1;
        if wc == '\0' {
            break;
        }
        if wc == ' ' || (wc == '.' && si != di) {
            loss = true;
            need_lfn = true;
            continue;
        }
        if i >= ni || si == di {
            if ni == 11 {
                loss = true;
                need_lfn = true;
                break;
            }
            if si != di {
                loss = true;
                need_lfn = true;
            }
            if si > di {
                break;
            }
            si = di;
            i = 8;
            ni = 11;
            b <<= 2;
            continue;
        }
        let mut c = wc as u32;
        if c >= 0x80 {
            need_lfn = true;
            c = match char_to_cp437(wc) {
                Some(oem) => CP437_UPPER[(oem & 0x7f) as usize] as u32,
                None => 0,
            };
        }
        if c == 0 || "+,;=[]".contains(char::from_u32(c).unwrap_or('\0')) {
            c = b'_' as u32;
            loss = true;
            need_lfn = true;
        } else if (b'A' as u32..=b'Z' as u32).contains(&c) {
            b |= 2;
        } else if (b'a' as u32..=b'z' as u32).contains(&c) {
            b |= 1;
            c -= 0x20;
        }
        sfn[i] = c as u8;
        i += 1;
    }
    if ni == 8 {
        b <<= 2;
    }
    if (b & 0x0c) == 0x0c || (b & 0x03) == 0x03 {
        need_lfn = true; // mixed case
    }
    let mut nt = 0;
    if !need_lfn {
        if b & 0x01 != 0 {
            nt |= 0x10;
        }
        if b & 0x04 != 0 {
            nt |= 0x08;
        }
    }
    Sfn {
        basis: sfn,
        loss,
        lfn: need_lfn,
        nt,
    }
}

/// FatFs's gen_numname: the short name with numeric tail `seq`
fn numbered_sfn(basis: &[u8; 11], lfn: &[char], seq: u32) -> [u8; 11] {
    let mut sfn = *basis;
    let mut seq = seq;
    if seq > 5 {
        // Many collisions: a hash instead of a sequence number
        let mut sreg = seq;
        for &c in lfn {
            let mut wc = c as u32 & 0xffff;
            for _ in 0..16 {
                sreg = (sreg << 1) + (wc & 1);
                wc >>= 1;
                if sreg & 0x10000 != 0 {
                    sreg ^= 0x11021;
                }
            }
        }
        seq = sreg;
    }
    let mut ns = [0u8; 8];
    let mut i = 7;
    loop {
        let mut c = (seq % 16) as u8 + b'0';
        seq /= 16;
        if c > b'9' {
            c += 7;
        }
        ns[i] = c;
        i -= 1;
        if i == 0 || seq == 0 {
            break;
        }
    }
    ns[i] = b'~';
    let mut j = 0;
    while j < i && sfn[j] != b' ' {
        j += 1;
    }
    while j < 8 {
        sfn[j] = if i < 8 { ns[i] } else { b' ' };
        i += 1;
        j += 1;
    }
    sfn
}

/// The short names FatFs would have given a directory's entries, created in
/// this order: a long name that doesn't fit gets the first free numeric tail.
fn short_names(names: &[OsString]) -> Vec<(Sfn, [u8; 11])> {
    let mut used = HashSet::new();
    names
        .iter()
        .map(|name| {
            let lfn = name_chars(name);
            let info = make_sfn(&lfn);
            let mut sfn = info.basis;
            if info.loss {
                for seq in 1..100 {
                    sfn = numbered_sfn(&info.basis, &lfn, seq);
                    if !used.contains(&sfn) {
                        break;
                    }
                }
            }
            used.insert(sfn);
            (info, sfn)
        })
        .collect()
}

/// FILINFO.altname for each entry: the short name, where FatFs gives one (a
/// long name, or a short name with lower case letters)
fn alt_names(names: &[OsString]) -> Vec<Vec<u8>> {
    short_names(names)
        .into_iter()
        .map(|(info, sfn)| {
            if !info.lfn && info.nt == 0 {
                return vec![];
            }
            let mut alt: Vec<u8> = sfn[..8].iter().copied().filter(|&c| c != b' ').collect();
            if sfn[8] != b' ' {
                alt.push(b'.');
                alt.extend(sfn[8..].iter().copied().filter(|&c| c != b' '));
            }
            alt
        })
        .collect()
}

// ---- guest memory ---------------------------------------------------------

fn peek32<M: Machine>(m: &M, addr: u32) -> u32 {
    (0..4).fold(0, |v, i| v | (m.peek(addr + i) as u32) << (8 * i))
}

fn poke32<M: Machine>(m: &mut M, addr: u32, value: u32) {
    for i in 0..4 {
        m.poke(addr + i, (value >> (8 * i)) as u8);
    }
}

fn memset<M: Machine>(m: &mut M, addr: u32, value: u8, len: u32) {
    for i in 0..len {
        m.poke(addr + i, value);
    }
}

fn memcpy<M: Machine>(m: &mut M, addr: u32, data: &[u8]) {
    for (i, b) in data.iter().enumerate() {
        m.poke(addr + i as u32, *b);
    }
}

/// FAT date and time of the last modification, in local time
fn fat_datetime(meta: &Metadata) -> (u16, u16) {
    const EARLIEST: (u16, u16) = ((1 << 5) | 1, 0); // 1980-01-01 00:00:00
    let mtime = filetime::FileTime::from_last_modification_time(meta);
    let Some(utc) = chrono::DateTime::from_timestamp(mtime.unix_seconds(), 0) else {
        return EARLIEST;
    };
    let t = utc.with_timezone(&chrono::Local);
    match t.year() {
        ..1980 => EARLIEST,
        2108.. => ((127 << 9) | (12 << 5) | 31, (23 << 11) | (59 << 5) | 29),
        year => (
            (((year - 1980) as u16) << 9) | ((t.month() as u16) << 5) | t.day() as u16,
            ((t.hour() as u16) << 11) | ((t.minute() as u16) << 5) | (t.second() as u16 / 2),
        ),
    }
}

fn write_filinfo<M: Machine>(m: &mut M, fno: u32, fname: &[u8], alt_name: &[u8], meta: &Metadata) {
    memset(m, fno, 0, FNO_SIZE);
    let size = if meta.is_dir() {
        0
    } else {
        meta.len().min(u32::MAX as u64) as u32
    };
    poke32(m, fno + FNO_FSIZE, size);
    let (date, time) = fat_datetime(meta);
    memcpy(m, fno + FNO_FDATE, &date.to_le_bytes());
    memcpy(m, fno + FNO_FTIME, &time.to_le_bytes());
    let mut attr = if meta.is_dir() { AM_DIR } else { AM_ARC };
    if meta.permissions().readonly() {
        attr |= AM_RDO;
    }
    m.poke(fno + FNO_FATTRIB, attr);
    memcpy(m, fno + FNO_ALTNAME, &alt_name[..alt_name.len().min(12)]);
    memcpy(m, fno + FNO_FNAME, &fname[..fname.len().min(MAX_LFN)]);
}

#[cfg(test)]
mod tests {
    use super::*;

    fn chars(s: &str) -> Vec<char> {
        s.chars().collect()
    }

    fn alts(names: &[&str]) -> Vec<String> {
        let names: Vec<OsString> = names.iter().map(OsString::from).collect();
        alt_names(&names)
            .into_iter()
            .map(|a| a.iter().map(|&b| cp437_to_char(b)).collect())
            .collect()
    }

    #[test]
    fn short_names_as_fatfs() {
        assert_eq!(
            alts(&[
                "st.txt",
                "A Long Name.txt",
                "UPPER.TXT",
                "MiXeD.TxT",
                "readme.TXT"
            ]),
            ["ST.TXT", "ALONGN~1.TXT", "", "MIXED.TXT", "README.TXT"]
        );
        assert_eq!(
            alts(&[
                "a long one.txt",
                "a long two.txt",
                ".bashrc",
                "café.txt",
                "a+b"
            ]),
            [
                "ALONGO~1.TXT",
                "ALONGT~1.TXT",
                "~1.BAS",
                "CAFE.TXT",
                "A_B~1"
            ]
        );
        // collisions: ~1 to ~5, then a hash
        let names: Vec<String> = (0..7).map(|i| format!("longfilename{}.txt", i)).collect();
        let names: Vec<&str> = names.iter().map(|s| s.as_str()).collect();
        let a = alts(&names);
        assert_eq!(
            &a[..5],
            [
                "LONGFI~1.TXT",
                "LONGFI~2.TXT",
                "LONGFI~3.TXT",
                "LONGFI~4.TXT",
                "LONGFI~5.TXT"
            ]
        );
        assert!(a[5].starts_with("LO") && a[5].contains('~') && a[5].ends_with(".TXT"));
        assert_ne!(a[5], a[6]);
    }

    /// Guest memory, with FatFs calls made as from C
    struct Mem(Vec<u8>);

    struct Guest {
        mem: Mem,
        fs: HostFs,
        dir: PathBuf,
    }

    impl Machine for Mem {
        fn peek(&self, address: u32) -> u8 {
            self.0[address as usize]
        }
        fn poke(&mut self, address: u32, value: u8) {
            self.0[address as usize] = value;
        }
        fn use_cycles(&self, _cycles: i32) {}
        fn port_in(&mut self, _address: u16) -> u8 {
            0
        }
        fn port_out(&mut self, _address: u16, _value: u8) {}
    }

    const SP: u32 = 0x1000;
    const STR: u32 = 0x2000; // strings passed as arguments
    const BUF: u32 = 0x3000; // FIL, DIR, FILINFO, buffers

    impl Guest {
        fn new(test: &str) -> Guest {
            let dir =
                std::env::temp_dir().join(format!("hostfs-test-{}-{}", test, std::process::id()));
            let _ = fs::remove_dir_all(&dir);
            fs::create_dir(&dir).unwrap();
            let mut fs = HostFs::default();
            fs.set_root(dir.clone());
            Guest {
                mem: Mem(vec![0; 0x10000]),
                fs,
                dir,
            }
        }

        /// Call with 24-bit arguments; byte strings are put in memory
        fn call(&mut self, call: Call, args: &[Arg]) -> u32 {
            let mut s = STR;
            for (i, arg) in args.iter().enumerate() {
                let v = match arg {
                    Arg::N(n) => *n,
                    Arg::S(bytes) => {
                        let at = s;
                        self.mem.0[at as usize..at as usize + bytes.len()].copy_from_slice(bytes);
                        self.mem.0[at as usize + bytes.len()] = 0;
                        s += bytes.len() as u32 + 1;
                        at
                    }
                };
                self.mem._poke24(SP + 3 + 3 * i as u32, v);
            }
            self.fs.call(call, &mut self.mem, SP)
        }

        fn cstr(&self, at: u32) -> Vec<u8> {
            self.mem.0[at as usize..]
                .iter()
                .copied()
                .take_while(|&b| b != 0)
                .collect()
        }
    }

    impl Drop for Guest {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.dir);
        }
    }

    enum Arg<'a> {
        N(u32),
        S(&'a [u8]),
    }
    use Arg::*;

    #[test]
    fn names_on_the_host() {
        let mut g = Guest::new("names");
        for name in ["a+b.txt", "A Long Name.txt", "café.txt"] {
            fs::write(g.dir.join(name), name).unwrap();
        }
        let fno = BUF;
        // short name aliases
        assert_eq!(g.call(Call::Stat, &[S(b"A_B~1.TXT"), N(fno)]), FR_OK);
        assert_eq!(peek32(&g.mem, fno + FNO_FSIZE), 7);
        assert_eq!(g.call(Call::Stat, &[S(b"alongn~1.txt"), N(fno)]), FR_OK);
        assert_eq!(g.cstr(fno + FNO_ALTNAME), b"ALONGN~1.TXT");
        assert_eq!(g.call(Call::Stat, &[S(b"CAFE.TXT"), N(fno)]), FR_OK);
        // CP437 names are Unicode on the host
        assert_eq!(g.call(Call::Stat, &[S(b"CAF\x90.TXT"), N(fno)]), FR_OK);
        assert_eq!(g.cstr(fno + FNO_FNAME), b"CAF\x90.TXT"); // as asked
        assert_eq!(
            g.call(
                Call::Open,
                &[
                    N(BUF),
                    S(b"n\x82w.txt"),
                    N((FA_WRITE | FA_CREATE_NEW) as u32)
                ]
            ),
            FR_OK
        );
        assert_eq!(g.call(Call::Close, &[N(BUF)]), FR_OK);
        assert!(g.dir.join("néw.txt").exists());
        // not found, rather than the current directory
        assert_eq!(g.call(Call::Unlink, &[S(b"caf\x82.dat")]), FR_NO_FILE);
        assert!(g.dir.exists());
    }

    #[cfg(unix)]
    #[test]
    fn non_utf8_host_name() {
        use std::os::unix::ffi::OsStrExt;
        let mut g = Guest::new("nonutf8");
        fs::write(g.dir.join(OsStr::from_bytes(b"bad\xff.txt")), "x").unwrap();
        let (dp, fno) = (BUF, BUF + 0x100);
        assert_eq!(g.call(Call::Opendir, &[N(dp), S(b"/")]), FR_OK);
        assert_eq!(g.call(Call::Readdir, &[N(dp), N(fno)]), FR_OK);
        assert_eq!(g.cstr(fno + FNO_FNAME), b"bad?.txt");
        assert_eq!(g.cstr(fno + FNO_ALTNAME), b"BAD_~1.TXT");
        // reachable by its short name
        assert_eq!(g.call(Call::Stat, &[S(b"BAD_~1.TXT"), N(fno)]), FR_OK);
    }

    #[test]
    fn cwd_follows_rename() {
        let mut g = Guest::new("cwd");
        assert_eq!(g.call(Call::Mkdir, &[S(b"d")]), FR_OK);
        assert_eq!(g.call(Call::Mkdir, &[S(b"d/e")]), FR_OK);
        assert_eq!(g.call(Call::Chdir, &[S(b"d/e")]), FR_OK);
        assert_eq!(g.call(Call::Rename, &[S(b"/d"), S(b"/f")]), FR_OK);
        assert_eq!(g.call(Call::Getcwd, &[N(BUF), N(100)]), FR_OK);
        assert_eq!(g.cstr(BUF), b"/f/e");
    }

    #[test]
    fn getfree() {
        let mut g = Guest::new("getfree");
        assert_eq!(
            g.call(Call::Getfree, &[S(b""), N(BUF), N(BUF + 4)]),
            FR_NOT_ENABLED
        );
        const FATFS: u32 = 0x4000;
        assert_eq!(g.call(Call::Mount, &[N(FATFS), S(b""), N(1)]), FR_OK);
        assert_eq!(
            g.call(Call::Getfree, &[N(0), N(BUF), N(BUF + 4)]),
            FR_INVALID_DRIVE
        );
        assert_eq!(g.call(Call::Getfree, &[S(b""), N(BUF), N(BUF + 4)]), FR_OK);
        assert_eq!(g.mem._peek24(BUF + 4), FATFS);
        assert_eq!(g.mem._peek16(FATFS + 9), 64); // FATFS.csize
        assert_eq!(peek32(&g.mem, FATFS + 18), peek32(&g.mem, BUF)); // free_clst
    }

    #[test]
    fn segments() {
        let seg = |s: &str| {
            let mut pos = 0;
            next_segment(s.as_bytes(), &mut pos)
                .map(|(n, dot, last)| (n.iter().collect::<String>(), dot, last))
        };
        assert_eq!(seg("trail. "), Ok(("trail".into(), false, true)));
        assert_eq!(seg("a/b"), Ok(("a".into(), false, false)));
        assert_eq!(seg("../"), Ok(("..".into(), true, true)));
        assert_eq!(seg("..."), Err(FR_INVALID_NAME));
        assert_eq!(seg("a*b"), Err(FR_INVALID_NAME));
        assert_eq!(strip_drive(b"0:/x"), Ok(&b"/x"[..]));
        assert_eq!(strip_drive(b"1:/x"), Err(FR_INVALID_DRIVE));
        assert_eq!(strip_drive(b"a/b:c"), Err(FR_INVALID_DRIVE));
        assert!(eq_ignore_case(&chars("Café"), &chars("CAFÉ")));
    }
}
