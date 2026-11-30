//! Reading a GGUF file: the header, the metadata, and where each tensor sits.
//!
//! The file is mapped, not read. See the note in Cargo.toml about why — the
//! short version is that 85 MB of weights as page cache costs a desktop
//! nothing and 85 MB of anonymous memory costs it 85 MB.
//!
//! Only the parts of the format Starx's own model actually uses are parsed,
//! and anything else is a clear error rather than a guess. A runtime that
//! silently mis-reads a tensor produces fluent nonsense, which is the most
//! expensive kind of wrong: it looks like a bad model rather than a bad
//! reader.

use std::collections::HashMap;
use std::path::Path;

/// A read-only mapping of the whole file.
///
/// `Send`/`Sync` by hand: the mapping is `PROT_READ`, it is never unmapped
/// while any `Gguf` borrowing it is alive, and nothing writes through the
/// pointer. Those three facts are what the marker traits are promising.
pub struct Mapped {
    ptr: *const u8,
    len: usize,
}

unsafe impl Send for Mapped {}
unsafe impl Sync for Mapped {}

impl Mapped {
    pub fn open(path: &Path) -> Result<Mapped, String> {
        use std::os::unix::ffi::OsStrExt;

        let c = std::ffi::CString::new(path.as_os_str().as_bytes())
            .map_err(|_| "model path contains a NUL".to_string())?;

        // SAFETY: `c` is a valid NUL-terminated path for the duration of the
        // call; the result is checked against the documented failure value.
        let fd = unsafe { libc::open(c.as_ptr(), libc::O_RDONLY | libc::O_CLOEXEC) };
        if fd < 0 {
            return Err(format!(
                "{}: {}",
                path.display(),
                std::io::Error::last_os_error()
            ));
        }

        let mut st: libc::stat = unsafe { std::mem::zeroed() };
        // SAFETY: `fd` is open and `st` is a valid, correctly sized stat.
        if unsafe { libc::fstat(fd, &mut st) } != 0 {
            let e = std::io::Error::last_os_error();
            unsafe { libc::close(fd) };
            return Err(format!("{}: {e}", path.display()));
        }
        let len = st.st_size as usize;
        if len < 24 {
            unsafe { libc::close(fd) };
            return Err(format!("{}: too small to be a GGUF file", path.display()));
        }

        // SAFETY: `fd` refers to a regular file of at least `len` bytes.
        let ptr = unsafe {
            libc::mmap(
                std::ptr::null_mut(),
                len,
                libc::PROT_READ,
                libc::MAP_PRIVATE,
                fd,
                0,
            )
        };
        // The mapping keeps its own reference to the file; the descriptor is
        // not needed past this point and leaking it would leak one per load.
        unsafe { libc::close(fd) };

        if ptr == libc::MAP_FAILED {
            return Err(format!(
                "{}: mmap: {}",
                path.display(),
                std::io::Error::last_os_error()
            ));
        }

        Ok(Mapped {
            ptr: ptr as *const u8,
            len,
        })
    }

    pub fn bytes(&self) -> &[u8] {
        // SAFETY: the mapping covers exactly `len` readable bytes and lives as
        // long as `self`.
        unsafe { std::slice::from_raw_parts(self.ptr, self.len) }
    }
}

impl Drop for Mapped {
    fn drop(&mut self) {
        // SAFETY: `ptr`/`len` are the values returned by the `mmap` above and
        // are unmapped exactly once.
        unsafe { libc::munmap(self.ptr as *mut libc::c_void, self.len) };
    }
}

/// A metadata value. Only the shapes this model's metadata actually contains
/// are kept apart; the rest are read (so the cursor stays aligned) and dropped.
#[derive(Debug, Clone)]
pub enum Value {
    U32(u32),
    I32(i32),
    F32(f32),
    U64(u64),
    Str(String),
    Strings(Vec<String>),
    Ints(Vec<i32>),
    /// Read and discarded — present so an unexpected key cannot desynchronise
    /// the parse, only make its own value unavailable.
    Other,
}

/// Where one tensor lives and what it is.
#[derive(Debug, Clone)]
pub struct TensorInfo {
    pub name: String,
    /// GGUF order: `dims[0]` is the length of a row, `dims[1]` the number of
    /// rows. A `[640, 33039]` tensor is 33039 rows of 640, i.e. a 640-input
    /// 33039-output projection — not the other way round.
    pub dims: Vec<u64>,
    pub kind: Kind,
    /// Byte offset from the start of the tensor data section, not the file.
    pub offset: u64,
}

impl TensorInfo {
    /// Elements per row.
    pub fn row_len(&self) -> usize {
        self.dims.first().copied().unwrap_or(0) as usize
    }

    /// Number of rows. A 1-D tensor is one row.
    pub fn rows(&self) -> usize {
        self.dims.get(1).copied().unwrap_or(1) as usize
    }

    pub fn elements(&self) -> usize {
        self.dims.iter().product::<u64>() as usize
    }
}

/// The tensor formats this runtime understands.
///
/// Deliberately not "everything ggml has". Tiny 1.1 is stored as F32 norms,
/// Q5_1 projections and Q8_0 projections, and an F16 copy of the same model
/// exists for checking the quantised path against. Those four are implemented
/// and the rest are refused by name at load time, which fails on the console
/// at startup rather than in the middle of somebody's first answer.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Kind {
    F32,
    F16,
    Q5_1,
    Q8_0,
}

impl Kind {
    fn from_id(id: u32) -> Option<Kind> {
        match id {
            0 => Some(Kind::F32),
            1 => Some(Kind::F16),
            7 => Some(Kind::Q5_1),
            8 => Some(Kind::Q8_0),
            _ => None,
        }
    }

    /// ggml's name for the id, so an unsupported file says which format it is
    /// rather than a number.
    fn name(id: u32) -> &'static str {
        match id {
            0 => "F32",
            1 => "F16",
            2 => "Q4_0",
            3 => "Q4_1",
            6 => "Q5_0",
            7 => "Q5_1",
            8 => "Q8_0",
            9 => "Q8_1",
            10 => "Q2_K",
            11 => "Q3_K",
            12 => "Q4_K",
            13 => "Q5_K",
            14 => "Q6_K",
            15 => "Q8_K",
            _ => "unknown",
        }
    }

    /// Elements per stored block. 1 for the unquantised formats.
    pub fn block(self) -> usize {
        match self {
            Kind::F32 | Kind::F16 => 1,
            Kind::Q5_1 | Kind::Q8_0 => 32,
        }
    }

    /// Bytes per stored block.
    pub fn block_bytes(self) -> usize {
        match self {
            Kind::F32 => 4,
            Kind::F16 => 2,
            // d, m, 4 bytes of high bits, 16 packed nibbles.
            Kind::Q5_1 => 2 + 2 + 4 + 16,
            // d, 32 signed bytes.
            Kind::Q8_0 => 2 + 32,
        }
    }

    pub fn row_bytes(self, row_len: usize) -> usize {
        row_len / self.block() * self.block_bytes()
    }
}

pub struct Gguf {
    map: Mapped,
    pub meta: HashMap<String, Value>,
    pub tensors: HashMap<String, TensorInfo>,
    /// File offset of the tensor data section.
    data: usize,
}

/// A cursor that cannot read past the end of the file.
///
/// Every read is checked. A truncated or corrupt model is a plausible thing to
/// be handed — a half-finished copy off a USB stick is the obvious way — and
/// the difference between a checked read and an unchecked one there is an
/// error message versus a segmentation fault in PID of the assistant.
struct Cursor<'a> {
    b: &'a [u8],
    at: usize,
}

impl<'a> Cursor<'a> {
    fn take(&mut self, n: usize) -> Result<&'a [u8], String> {
        let end = self.at.checked_add(n).ok_or("metadata length overflow")?;
        if end > self.b.len() {
            return Err(format!(
                "file ends inside the header (wanted {n} bytes at {})",
                self.at
            ));
        }
        let s = &self.b[self.at..end];
        self.at = end;
        Ok(s)
    }

    fn u32(&mut self) -> Result<u32, String> {
        Ok(u32::from_le_bytes(self.take(4)?.try_into().unwrap()))
    }

    fn u64(&mut self) -> Result<u64, String> {
        Ok(u64::from_le_bytes(self.take(8)?.try_into().unwrap()))
    }

    fn string(&mut self) -> Result<String, String> {
        let n = self.u64()? as usize;
        let b = self.take(n)?;
        // Lossy rather than strict: a token that is half of a multi-byte
        // sequence is normal in a byte-level BPE vocabulary, and refusing to
        // load a model over one would be absurd. The tokenizer works on the
        // bytes anyway; this string is for diagnostics.
        Ok(String::from_utf8_lossy(b).into_owned())
    }

    fn value(&mut self, ty: u32) -> Result<Value, String> {
        Ok(match ty {
            0 => Value::U32(self.take(1)?[0] as u32),
            1 => Value::I32(self.take(1)?[0] as i8 as i32),
            2 => Value::U32(u16::from_le_bytes(self.take(2)?.try_into().unwrap()) as u32),
            3 => Value::I32(i16::from_le_bytes(self.take(2)?.try_into().unwrap()) as i32),
            4 => Value::U32(self.u32()?),
            5 => Value::I32(self.u32()? as i32),
            6 => Value::F32(f32::from_bits(self.u32()?)),
            7 => Value::U32(self.take(1)?[0] as u32),
            8 => Value::Str(self.string()?),
            9 => {
                let et = self.u32()?;
                let n = self.u64()? as usize;
                match et {
                    8 => {
                        let mut v = Vec::with_capacity(n.min(1 << 20));
                        for _ in 0..n {
                            v.push(self.string()?);
                        }
                        Value::Strings(v)
                    }
                    4 | 5 => {
                        let mut v = Vec::with_capacity(n.min(1 << 20));
                        for _ in 0..n {
                            v.push(self.u32()? as i32);
                        }
                        Value::Ints(v)
                    }
                    _ => {
                        // Skip it, but only by walking each element: element
                        // sizes vary and a wrong stride here would corrupt
                        // every key after this one.
                        for _ in 0..n {
                            self.value(et)?;
                        }
                        Value::Other
                    }
                }
            }
            10 => Value::U64(self.u64()?),
            11 => Value::U64(self.u64()?),
            12 => {
                self.take(8)?;
                Value::Other
            }
            _ => return Err(format!("unknown metadata type {ty}")),
        })
    }
}

impl Gguf {
    pub fn open(path: &Path) -> Result<Gguf, String> {
        let map = Mapped::open(path)?;

        // The cursor borrows the mapping, and the mapping is moved into the
        // returned struct afterwards. Parsing inside a block keeps that borrow
        // from outliving the move; the pointer the slice came from is stable
        // across the move because it is the mmap address, not the struct.
        let (meta, tensors, data) = {
            let bytes = map.bytes();
            let mut c = Cursor { b: bytes, at: 0 };

            if c.take(4)? != b"GGUF" {
                return Err(format!("{}: not a GGUF file", path.display()));
            }
            let version = c.u32()?;
            if version != 2 && version != 3 {
                return Err(format!("{}: GGUF version {version} is not supported", path.display()));
            }
            let n_tensors = c.u64()? as usize;
            let n_meta = c.u64()? as usize;

            let mut meta = HashMap::with_capacity(n_meta);
            for _ in 0..n_meta {
                let k = c.string()?;
                let ty = c.u32()?;
                let v = c.value(ty)?;
                meta.insert(k, v);
            }

            let mut tensors = HashMap::with_capacity(n_tensors);
            for _ in 0..n_tensors {
                let name = c.string()?;
                let n_dims = c.u32()? as usize;
                if n_dims > 4 {
                    return Err(format!("{name}: {n_dims} dimensions"));
                }
                let mut dims = Vec::with_capacity(n_dims);
                for _ in 0..n_dims {
                    dims.push(c.u64()?);
                }
                let ty = c.u32()?;
                let offset = c.u64()?;
                let kind = Kind::from_id(ty).ok_or_else(|| {
                    format!(
                        "{name} is {} — this runtime reads F32, F16, Q5_1 and Q8_0",
                        Kind::name(ty)
                    )
                })?;
                if dims.first().copied().unwrap_or(0) as usize % kind.block() != 0 {
                    return Err(format!("{name}: row of {:?} is not a whole number of blocks", dims));
                }
                tensors.insert(
                    name.clone(),
                    TensorInfo {
                        name,
                        dims,
                        kind,
                        offset,
                    },
                );
            }

            // The data section starts at the next multiple of the alignment
            // after the header, and the alignment is itself metadata.
            let align = match meta.get("general.alignment") {
                Some(Value::U32(a)) if *a > 0 => *a as usize,
                _ => 32,
            };
            let data = (c.at + align - 1) / align * align;
            if data > bytes.len() {
                return Err(format!("{}: header runs past the end of the file", path.display()));
            }
            (meta, tensors, data)
        };

        let g = Gguf {
            map,
            meta,
            tensors,
            data,
        };

        // Every tensor is bounds-checked once, here, rather than on each
        // access in the hot loop. A model that would read past the end of the
        // file is refused at load: the alternative is a fault forty layers
        // into somebody's first question.
        for t in g.tensors.values() {
            let need = t.kind.row_bytes(t.row_len()) * t.rows();
            let start = g.data + t.offset as usize;
            if start.checked_add(need).map_or(true, |e| e > g.map.bytes().len()) {
                return Err(format!(
                    "{}: {} needs {need} bytes at {start} and the file is {} long",
                    path.display(),
                    t.name,
                    g.map.bytes().len()
                ));
            }
        }

        Ok(g)
    }

    /// The bytes of one tensor. Bounds were checked at load.
    pub fn data(&self, t: &TensorInfo) -> &[u8] {
        let start = self.data + t.offset as usize;
        let need = t.kind.row_bytes(t.row_len()) * t.rows();
        &self.map.bytes()[start..start + need]
    }

    pub fn tensor(&self, name: &str) -> Result<&TensorInfo, String> {
        self.tensors
            .get(name)
            .ok_or_else(|| format!("the model has no tensor called {name}"))
    }

    pub fn u32(&self, key: &str) -> Result<u32, String> {
        match self.meta.get(key) {
            Some(Value::U32(v)) => Ok(*v),
            Some(Value::U64(v)) => Ok(*v as u32),
            Some(Value::I32(v)) if *v >= 0 => Ok(*v as u32),
            _ => Err(format!("the model does not say {key}")),
        }
    }

    pub fn f32(&self, key: &str) -> Result<f32, String> {
        match self.meta.get(key) {
            Some(Value::F32(v)) => Ok(*v),
            _ => Err(format!("the model does not say {key}")),
        }
    }

    pub fn string(&self, key: &str) -> Option<&str> {
        match self.meta.get(key) {
            Some(Value::Str(s)) => Some(s),
            _ => None,
        }
    }

    pub fn strings(&self, key: &str) -> Result<&[String], String> {
        match self.meta.get(key) {
            Some(Value::Strings(v)) => Ok(v),
            _ => Err(format!("the model does not say {key}")),
        }
    }

    pub fn ints(&self, key: &str) -> Option<&[i32]> {
        match self.meta.get(key) {
            Some(Value::Ints(v)) => Some(v),
            _ => None,
        }
    }
}
