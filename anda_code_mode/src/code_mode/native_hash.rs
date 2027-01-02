//! Streaming native Rust `hashlib` module (`sha2` + `sha3`) with O(1) memory.
//!
//! Registered directly into the RustPython VM so both user scripts and frozen
//! standard-library modules (such as `hmac`) use native streaming hashers.

pub(crate) use hashlib::{hex_encode as hex_encode_bytes, module_def};

#[rustpython_vm::pymodule]
mod hashlib {
    use rustpython_vm::{
        Py, PyObjectRef, PyPayload, PyResult, VirtualMachine,
        builtins::{PyFrozenSet, PyStrRef},
        function::{ArgBytesLike, OptionalArg},
        pyclass,
    };
    use sha2::Digest;
    use std::cell::RefCell;

    const ALGORITHMS: [&str; 8] = [
        "sha224", "sha256", "sha384", "sha512", "sha3_224", "sha3_256", "sha3_384", "sha3_512",
    ];

    #[derive(Clone)]
    enum Hasher {
        Sha224(sha2::Sha224),
        Sha256(sha2::Sha256),
        Sha384(sha2::Sha384),
        Sha512(sha2::Sha512),
        Sha3_224(sha3::Sha3_224),
        Sha3_256(sha3::Sha3_256),
        Sha3_384(sha3::Sha3_384),
        Sha3_512(sha3::Sha3_512),
    }

    impl Hasher {
        fn new(name: &str) -> Option<Self> {
            match name {
                "sha224" => Some(Self::Sha224(sha2::Sha224::new())),
                "sha256" => Some(Self::Sha256(sha2::Sha256::new())),
                "sha384" => Some(Self::Sha384(sha2::Sha384::new())),
                "sha512" => Some(Self::Sha512(sha2::Sha512::new())),
                "sha3_224" => Some(Self::Sha3_224(sha3::Sha3_224::new())),
                "sha3_256" => Some(Self::Sha3_256(sha3::Sha3_256::new())),
                "sha3_384" => Some(Self::Sha3_384(sha3::Sha3_384::new())),
                "sha3_512" => Some(Self::Sha3_512(sha3::Sha3_512::new())),
                _ => None,
            }
        }

        fn name(&self) -> &'static str {
            match self {
                Self::Sha224(_) => "sha224",
                Self::Sha256(_) => "sha256",
                Self::Sha384(_) => "sha384",
                Self::Sha512(_) => "sha512",
                Self::Sha3_224(_) => "sha3_224",
                Self::Sha3_256(_) => "sha3_256",
                Self::Sha3_384(_) => "sha3_384",
                Self::Sha3_512(_) => "sha3_512",
            }
        }

        fn digest_size(&self) -> usize {
            match self {
                Self::Sha224(_) | Self::Sha3_224(_) => 28,
                Self::Sha256(_) | Self::Sha3_256(_) => 32,
                Self::Sha384(_) | Self::Sha3_384(_) => 48,
                Self::Sha512(_) | Self::Sha3_512(_) => 64,
            }
        }

        fn block_size(&self) -> usize {
            match self {
                Self::Sha224(_) | Self::Sha256(_) => 64,
                Self::Sha384(_) | Self::Sha512(_) => 128,
                Self::Sha3_224(_) => 144,
                Self::Sha3_256(_) => 136,
                Self::Sha3_384(_) => 104,
                Self::Sha3_512(_) => 72,
            }
        }

        fn update(&mut self, data: &[u8]) {
            match self {
                Self::Sha224(h) => h.update(data),
                Self::Sha256(h) => h.update(data),
                Self::Sha384(h) => h.update(data),
                Self::Sha512(h) => h.update(data),
                Self::Sha3_224(h) => h.update(data),
                Self::Sha3_256(h) => h.update(data),
                Self::Sha3_384(h) => h.update(data),
                Self::Sha3_512(h) => h.update(data),
            }
        }

        fn digest(&self) -> Vec<u8> {
            match self {
                Self::Sha224(h) => h.clone().finalize().to_vec(),
                Self::Sha256(h) => h.clone().finalize().to_vec(),
                Self::Sha384(h) => h.clone().finalize().to_vec(),
                Self::Sha512(h) => h.clone().finalize().to_vec(),
                Self::Sha3_224(h) => h.clone().finalize().to_vec(),
                Self::Sha3_256(h) => h.clone().finalize().to_vec(),
                Self::Sha3_384(h) => h.clone().finalize().to_vec(),
                Self::Sha3_512(h) => h.clone().finalize().to_vec(),
            }
        }
    }

    pub(crate) fn hex_encode(bytes: &[u8]) -> String {
        const HEX: &[u8; 16] = b"0123456789abcdef";
        let mut out = Vec::with_capacity(bytes.len() * 2);
        for &b in bytes {
            out.push(HEX[(b >> 4) as usize]);
            out.push(HEX[(b & 0x0f) as usize]);
        }
        // SAFETY: `HEX` contains only ASCII bytes.
        unsafe { String::from_utf8_unchecked(out) }
    }

    #[pyclass(no_attr, name = "HASH", unhashable = true)]
    #[derive(PyPayload)]
    struct PyHash {
        state: RefCell<Hasher>,
    }

    impl std::fmt::Debug for PyHash {
        fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
            f.debug_struct("PyHash")
                .field("name", &self.state.borrow().name())
                .finish()
        }
    }

    #[pyclass]
    impl PyHash {
        #[pygetset]
        fn name(zelf: &Py<Self>) -> &'static str {
            zelf.state.borrow().name()
        }

        #[pygetset]
        fn digest_size(zelf: &Py<Self>) -> usize {
            zelf.state.borrow().digest_size()
        }

        #[pygetset]
        fn block_size(zelf: &Py<Self>) -> usize {
            zelf.state.borrow().block_size()
        }

        #[pymethod]
        fn update(zelf: &Py<Self>, data: ArgBytesLike) {
            data.with_ref(|bytes| zelf.state.borrow_mut().update(bytes));
        }

        #[pymethod]
        fn digest(zelf: &Py<Self>) -> Vec<u8> {
            zelf.state.borrow().digest()
        }

        #[pymethod]
        fn hexdigest(zelf: &Py<Self>) -> String {
            hex_encode(&zelf.state.borrow().digest())
        }

        #[pymethod]
        fn copy(zelf: &Py<Self>) -> Self {
            Self {
                state: RefCell::new(zelf.state.borrow().clone()),
            }
        }
    }

    fn make_hash(
        alg: &str,
        data: OptionalArg<ArgBytesLike>,
        vm: &VirtualMachine,
    ) -> PyResult<PyHash> {
        let key = alg.to_ascii_lowercase().replace('-', "_");
        let mut hasher = Hasher::new(&key)
            .ok_or_else(|| vm.new_value_error(format!("unsupported hash type {alg}")))?;
        if let OptionalArg::Present(buf) = data {
            buf.with_ref(|bytes| hasher.update(bytes));
        }
        Ok(PyHash {
            state: RefCell::new(hasher),
        })
    }

    #[pyfunction]
    fn new(
        name: PyStrRef,
        data: OptionalArg<ArgBytesLike>,
        vm: &VirtualMachine,
    ) -> PyResult<PyHash> {
        make_hash(&name.to_string_lossy(), data, vm)
    }

    #[pyfunction]
    fn sha224(data: OptionalArg<ArgBytesLike>, vm: &VirtualMachine) -> PyResult<PyHash> {
        make_hash("sha224", data, vm)
    }

    #[pyfunction]
    fn sha256(data: OptionalArg<ArgBytesLike>, vm: &VirtualMachine) -> PyResult<PyHash> {
        make_hash("sha256", data, vm)
    }

    #[pyfunction]
    fn sha384(data: OptionalArg<ArgBytesLike>, vm: &VirtualMachine) -> PyResult<PyHash> {
        make_hash("sha384", data, vm)
    }

    #[pyfunction]
    fn sha512(data: OptionalArg<ArgBytesLike>, vm: &VirtualMachine) -> PyResult<PyHash> {
        make_hash("sha512", data, vm)
    }

    #[pyfunction]
    fn sha3_224(data: OptionalArg<ArgBytesLike>, vm: &VirtualMachine) -> PyResult<PyHash> {
        make_hash("sha3_224", data, vm)
    }

    #[pyfunction]
    fn sha3_256(data: OptionalArg<ArgBytesLike>, vm: &VirtualMachine) -> PyResult<PyHash> {
        make_hash("sha3_256", data, vm)
    }

    #[pyfunction]
    fn sha3_384(data: OptionalArg<ArgBytesLike>, vm: &VirtualMachine) -> PyResult<PyHash> {
        make_hash("sha3_384", data, vm)
    }

    #[pyfunction]
    fn sha3_512(data: OptionalArg<ArgBytesLike>, vm: &VirtualMachine) -> PyResult<PyHash> {
        make_hash("sha3_512", data, vm)
    }

    #[pyattr]
    fn algorithms_guaranteed(vm: &VirtualMachine) -> PyObjectRef {
        let items: Vec<PyObjectRef> = ALGORITHMS
            .iter()
            .map(|&name| vm.ctx.new_str(name).into())
            .collect();
        PyFrozenSet::from_iter(vm, items)
            .expect("ascii str hashable")
            .into_pyobject(vm)
    }

    #[pyattr]
    fn algorithms_available(vm: &VirtualMachine) -> PyObjectRef {
        algorithms_guaranteed(vm)
    }
}
