use crate::hostfs::Call;

#[derive(Clone, Default)]
pub struct MosMap {
    pub f_chdir: u32,
    pub _f_chdrive: u32,
    pub f_close: u32,
    pub f_closedir: u32,
    pub f_getcwd: u32,
    pub f_getfree: u32,
    pub f_getlabel: u32,
    pub _f_gets: u32,
    pub f_lseek: u32,
    pub f_mkdir: u32,
    pub f_mount: u32,
    pub f_open: u32,
    pub f_opendir: u32,
    pub _f_printf: u32,
    pub _f_putc: u32,
    pub _f_puts: u32,
    pub f_read: u32,
    pub f_readdir: u32,
    pub f_rename: u32,
    pub _f_setlabel: u32,
    pub f_stat: u32,
    pub f_sync: u32,
    pub f_truncate: u32,
    pub f_unlink: u32,
    pub f_write: u32,
}

impl MosMap {
    pub fn from_rom_descriptor_table(rom: &[u8]) -> Option<MosMap> {
        fn ld24(rom: &[u8]) -> u32 {
            rom[0] as u32 + ((rom[1] as u32) << 8) + ((rom[2] as u32) << 16)
        }
        // Does the rom have a descriptor table at 0x6b?
        if rom[0x6b] == b'M' && rom[0x6c] == b'O' && rom[0x6d] == b'S' && rom.len() >= 0x100 {
            let mut mos_map = MosMap::default();
            mos_map.f_chdir = ld24(&rom[0x6f..]);
            mos_map._f_chdrive = ld24(&rom[0x72..]);
            mos_map.f_close = ld24(&rom[0x75..]);
            mos_map.f_closedir = ld24(&rom[0x78..]);
            mos_map.f_getcwd = ld24(&rom[0x7b..]);
            mos_map.f_getfree = ld24(&rom[0x7e..]);
            mos_map.f_getlabel = ld24(&rom[0x81..]);
            mos_map._f_gets = ld24(&rom[0x84..]);
            mos_map.f_lseek = ld24(&rom[0x87..]);
            mos_map.f_mkdir = ld24(&rom[0x8a..]);
            mos_map.f_mount = ld24(&rom[0x8d..]);
            mos_map.f_open = ld24(&rom[0x90..]);
            mos_map.f_opendir = ld24(&rom[0x93..]);
            mos_map._f_printf = ld24(&rom[0x96..]);
            mos_map._f_putc = ld24(&rom[0x99..]);
            mos_map._f_puts = ld24(&rom[0x9c..]);
            mos_map.f_read = ld24(&rom[0x9f..]);
            mos_map.f_readdir = ld24(&rom[0xa2..]);
            mos_map.f_rename = ld24(&rom[0xa5..]);
            mos_map._f_setlabel = ld24(&rom[0xa8..]);
            mos_map.f_stat = ld24(&rom[0xab..]);
            mos_map.f_sync = ld24(&rom[0xae..]);
            mos_map.f_truncate = ld24(&rom[0xb1..]);
            mos_map.f_unlink = ld24(&rom[0xb4..]);
            mos_map.f_write = ld24(&rom[0xb7..]);
            Some(mos_map)
        } else {
            None
        }
    }

    pub fn from_symbol_map(
        map: std::collections::HashMap<String, u32>,
    ) -> Result<MosMap, &'static str> {
        let mut mos_map = MosMap::default();
        let err = "Missing MOS FS symbol in symbol map";

        mos_map.f_chdir = *(map.get("_f_chdir").ok_or(err)?);
        mos_map._f_chdrive = *(map.get("_f_chdrive").ok_or(err)?);
        mos_map.f_close = *(map.get("_f_close").ok_or(err)?);
        mos_map.f_closedir = *(map.get("_f_closedir").ok_or(err)?);
        mos_map.f_getcwd = *(map.get("_f_getcwd").ok_or(err)?);
        mos_map.f_getfree = *(map.get("_f_getfree").ok_or(err)?);
        mos_map.f_getlabel = *(map.get("_f_getlabel").ok_or(err)?);
        mos_map._f_gets = *(map.get("_f_gets").ok_or(err)?);
        mos_map.f_lseek = *(map.get("_f_lseek").ok_or(err)?);
        mos_map.f_mkdir = *(map.get("_f_mkdir").ok_or(err)?);
        mos_map.f_mount = *(map.get("_f_mount").ok_or(err)?);
        mos_map.f_open = *(map.get("_f_open").ok_or(err)?);
        mos_map.f_opendir = *(map.get("_f_opendir").ok_or(err)?);
        mos_map._f_printf = *(map.get("_f_printf").ok_or(err)?);
        mos_map._f_putc = *(map.get("_f_putc").ok_or(err)?);
        mos_map._f_puts = *(map.get("_f_puts").ok_or(err)?);
        mos_map.f_read = *(map.get("_f_read").ok_or(err)?);
        mos_map.f_readdir = *(map.get("_f_readdir").ok_or(err)?);
        mos_map.f_rename = *(map.get("_f_rename").ok_or(err)?);
        mos_map._f_setlabel = *(map.get("_f_setlabel").ok_or(err)?);
        mos_map.f_stat = *(map.get("_f_stat").ok_or(err)?);
        mos_map.f_sync = *(map.get("_f_sync").ok_or(err)?);
        mos_map.f_truncate = *(map.get("_f_truncate").ok_or(err)?);
        mos_map.f_unlink = *(map.get("_f_unlink").ok_or(err)?);
        mos_map.f_write = *(map.get("_f_write").ok_or(err)?);

        Ok(mos_map)
    }

    /// The hostfs function to run in place of the MOS FatFs function at
    /// `pc`, if any. f_gets, f_putc, f_puts, f_printf, f_setlabel and
    /// f_chdrive are left to MOS: they work through the trapped functions,
    /// or (f_setlabel) fail as on an unmounted volume.
    #[inline]
    pub fn call_at(&self, pc: u32) -> Option<Call> {
        let call = if pc == self.f_open {
            Call::Open
        } else if pc == self.f_close {
            Call::Close
        } else if pc == self.f_read {
            Call::Read
        } else if pc == self.f_write {
            Call::Write
        } else if pc == self.f_lseek {
            Call::Lseek
        } else if pc == self.f_truncate {
            Call::Truncate
        } else if pc == self.f_sync {
            Call::Sync
        } else if pc == self.f_opendir {
            Call::Opendir
        } else if pc == self.f_closedir {
            Call::Closedir
        } else if pc == self.f_readdir {
            Call::Readdir
        } else if pc == self.f_mkdir {
            Call::Mkdir
        } else if pc == self.f_unlink {
            Call::Unlink
        } else if pc == self.f_rename {
            Call::Rename
        } else if pc == self.f_stat {
            Call::Stat
        } else if pc == self.f_chdir {
            Call::Chdir
        } else if pc == self.f_getcwd {
            Call::Getcwd
        } else if pc == self.f_mount {
            Call::Mount
        } else if pc == self.f_getlabel {
            Call::Getlabel
        } else if pc == self.f_getfree {
            Call::Getfree
        } else {
            return None;
        };
        Some(call)
    }
}
