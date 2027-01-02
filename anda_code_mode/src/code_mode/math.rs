//! Compact `math` module for Code Mode scripts (backed by `pymath`).
//!
//! Adapted from RustPython 0.6.0 (`rustpython-stdlib/src/math.rs`) so the
//! worker gains `math` without the rest of `rustpython-stdlib`. Keep it in
//! step with `rustpython-vm` when upgrading. Changes: shared helpers replace
//! repeated argument handling, and fast paths without an effect on results are
//! gone.
//!
//! MIT License
//!
//! Copyright (c) 2025 RustPython Team
//!
//! Permission is hereby granted, free of charge, to any person obtaining a
//! copy of this software and associated documentation files (the
//! "Software"), to deal in the Software without restriction, including
//! without limitation the rights to use, copy, modify, merge, publish,
//! distribute, sublicense, and/or sell copies of the Software, and to permit
//! persons to whom the Software is furnished to do so, subject to the
//! following conditions:
//!
//! The above copyright notice and this permission notice shall be included
//! in all copies or substantial portions of the Software.
//!
//! THE SOFTWARE IS PROVIDED "AS IS", WITHOUT WARRANTY OF ANY KIND, EXPRESS
//! OR IMPLIED, INCLUDING BUT NOT LIMITED TO THE WARRANTIES OF
//! MERCHANTABILITY, FITNESS FOR A PARTICULAR PURPOSE AND NONINFRINGEMENT. IN
//! NO EVENT SHALL THE AUTHORS OR COPYRIGHT HOLDERS BE LIABLE FOR ANY CLAIM,
//! DAMAGES OR OTHER LIABILITY, WHETHER IN AN ACTION OF CONTRACT, TORT OR
//! OTHERWISE, ARISING FROM, OUT OF OR IN CONNECTION WITH THE SOFTWARE OR THE
//! USE OR OTHER DEALINGS IN THE SOFTWARE.

// The inner module's name is the Python module's name.
#![allow(clippy::module_inception)]

pub(crate) use math::module_def;

use rustpython_vm::{VirtualMachine, builtins::PyBaseExceptionRef};

pub(crate) fn pymath_exception(err: pymath::Error, vm: &VirtualMachine) -> PyBaseExceptionRef {
    match err {
        pymath::Error::EDOM => vm.new_value_error("math domain error"),
        pymath::Error::ERANGE => vm.new_overflow_error("math range error"),
    }
}

fn float_repr(value: f64) -> String {
    if value.is_nan() {
        "nan".to_owned()
    } else if value.is_infinite() {
        if value.is_sign_positive() {
            "inf".to_owned()
        } else {
            "-inf".to_owned()
        }
    } else {
        let s = format!("{value}");
        if !s.contains('.') && !s.contains('e') && !s.contains('E') {
            format!("{s}.0")
        } else {
            s
        }
    }
}

#[rustpython_vm::pymodule]
mod math {
    use malachite_bigint::BigInt;
    use num_traits::{Signed, ToPrimitive};
    use rustpython_vm::{
        AsObject, FromArgs, PyObject, PyObjectRef, PyRef, PyResult, VirtualMachine,
        builtins::{PyFloat, PyInt, PyIntRef, PyStrInterned, try_bigint_to_f64, try_f64_to_bigint},
        function::{
            ArgIndex, ArgIntoFloat, ArgIterable, Either, NameCoordinates, NameIntegers,
            OptionalArg, PosArgs,
        },
        identifier,
    };

    use super::{float_repr, pymath_exception};

    #[pyattr(name = "e")]
    const E: f64 = core::f64::consts::E;
    #[pyattr(name = "pi")]
    const PI: f64 = core::f64::consts::PI;
    #[pyattr(name = "tau")]
    const TAU: f64 = core::f64::consts::TAU;
    #[pyattr(name = "inf")]
    const INF: f64 = f64::INFINITY;
    #[pyattr(name = "nan")]
    const NAN: f64 = f64::NAN;

    fn map1(
        x: ArgIntoFloat,
        f: fn(f64) -> Result<f64, pymath::Error>,
        vm: &VirtualMachine,
    ) -> PyResult<f64> {
        f(x.into_float()).map_err(|e| pymath_exception(e, vm))
    }

    fn map1_dom(
        x: ArgIntoFloat,
        f: fn(f64) -> Result<f64, pymath::Error>,
        dom_msg: fn(f64) -> String,
        vm: &VirtualMachine,
    ) -> PyResult<f64> {
        let v = x.into_float();
        f(v).map_err(|e| match e {
            pymath::Error::EDOM => vm.new_value_error(dom_msg(v)),
            _ => pymath_exception(e, vm),
        })
    }

    fn map_log(
        x: PyObjectRef,
        big_f: fn(&BigInt) -> Result<f64, pymath::Error>,
        flt_f: fn(f64) -> Result<f64, pymath::Error>,
        vm: &VirtualMachine,
    ) -> PyResult<f64> {
        if let Some(i) = x.downcast_ref::<PyInt>() {
            return big_f(i.as_bigint()).map_err(|e| match e {
                pymath::Error::EDOM => vm.new_value_error("expected a positive input"),
                _ => pymath_exception(e, vm),
            });
        }
        let v = x.try_float(vm)?.to_f64();
        flt_f(v).map_err(|e| match e {
            pymath::Error::EDOM => {
                vm.new_value_error(format!("expected a positive input, got {}", float_repr(v)))
            }
            _ => pymath_exception(e, vm),
        })
    }

    fn round_op(
        x: PyObjectRef,
        attr: &'static PyStrInterned,
        op: fn(f64) -> f64,
        vm: &VirtualMachine,
    ) -> PyResult {
        if let Some(f) = x.downcast_ref_if_exact::<PyFloat>(vm) {
            return Ok(vm
                .ctx
                .new_int(try_f64_to_bigint(op(f.to_f64()), vm)?)
                .into());
        }
        if x.class().has_attr(attr) {
            return try_magic(attr, vm, &x);
        }
        if let Some(v) = x.try_float_opt(vm) {
            return Ok(vm
                .ctx
                .new_int(try_f64_to_bigint(op(v?.to_f64()), vm)?)
                .into());
        }
        Err(vm.new_type_error(format!("must be real number, not {}", x.class().name())))
    }

    fn try_magic(name: &'static PyStrInterned, vm: &VirtualMachine, value: &PyObject) -> PyResult {
        vm.get_method_or_type_error(value.to_owned(), name, || {
            format!(
                "type '{}' doesn't define '{}' method",
                value.class().name(),
                name.as_str()
            )
        })?
        .call((), vm)
    }

    #[pyfunction]
    fn fabs(x: ArgIntoFloat, vm: &VirtualMachine) -> PyResult<f64> {
        map1(x, pymath::math::fabs, vm)
    }
    #[pyfunction]
    fn isfinite(x: ArgIntoFloat) -> bool {
        pymath::math::isfinite(x.into_float())
    }
    #[pyfunction]
    fn isinf(x: ArgIntoFloat) -> bool {
        pymath::math::isinf(x.into_float())
    }
    #[pyfunction]
    fn isnan(x: ArgIntoFloat) -> bool {
        pymath::math::isnan(x.into_float())
    }
    #[pyfunction]
    fn copysign(x: ArgIntoFloat, y: ArgIntoFloat, vm: &VirtualMachine) -> PyResult<f64> {
        pymath::math::copysign(x.into_float(), y.into_float()).map_err(|e| pymath_exception(e, vm))
    }
    #[pyfunction]
    fn exp(x: ArgIntoFloat, vm: &VirtualMachine) -> PyResult<f64> {
        map1(x, pymath::math::exp, vm)
    }
    #[pyfunction]
    fn exp2(x: ArgIntoFloat, vm: &VirtualMachine) -> PyResult<f64> {
        map1(x, pymath::math::exp2, vm)
    }
    #[pyfunction]
    fn expm1(x: ArgIntoFloat, vm: &VirtualMachine) -> PyResult<f64> {
        map1(x, pymath::math::expm1, vm)
    }
    #[pyfunction]
    fn log1p(x: ArgIntoFloat, vm: &VirtualMachine) -> PyResult<f64> {
        map1(x, pymath::math::log1p, vm)
    }
    #[pyfunction]
    fn log2(x: PyObjectRef, vm: &VirtualMachine) -> PyResult<f64> {
        map_log(x, pymath::math::log2_bigint, pymath::math::log2, vm)
    }
    #[pyfunction]
    fn log10(x: PyObjectRef, vm: &VirtualMachine) -> PyResult<f64> {
        map_log(x, pymath::math::log10_bigint, pymath::math::log10, vm)
    }
    #[pyfunction]
    fn pow(x: ArgIntoFloat, y: ArgIntoFloat, vm: &VirtualMachine) -> PyResult<f64> {
        pymath::math::pow(x.into_float(), y.into_float()).map_err(|e| pymath_exception(e, vm))
    }
    #[pyfunction]
    fn sqrt(x: ArgIntoFloat, vm: &VirtualMachine) -> PyResult<f64> {
        map1_dom(
            x,
            pymath::math::sqrt,
            |v| format!("expected a nonnegative input, got {}", float_repr(v)),
            vm,
        )
    }
    #[pyfunction]
    fn cbrt(x: ArgIntoFloat, vm: &VirtualMachine) -> PyResult<f64> {
        map1(x, pymath::math::cbrt, vm)
    }
    #[pyfunction]
    fn acos(x: ArgIntoFloat, vm: &VirtualMachine) -> PyResult<f64> {
        map1_dom(
            x,
            pymath::math::acos,
            |v| {
                format!(
                    "expected a number in range from -1 up to 1, got {}",
                    float_repr(v)
                )
            },
            vm,
        )
    }
    #[pyfunction]
    fn asin(x: ArgIntoFloat, vm: &VirtualMachine) -> PyResult<f64> {
        map1_dom(
            x,
            pymath::math::asin,
            |v| {
                format!(
                    "expected a number in range from -1 up to 1, got {}",
                    float_repr(v)
                )
            },
            vm,
        )
    }
    #[pyfunction]
    fn atan(x: ArgIntoFloat, vm: &VirtualMachine) -> PyResult<f64> {
        map1(x, pymath::math::atan, vm)
    }
    #[pyfunction]
    fn atan2(y: ArgIntoFloat, x: ArgIntoFloat, vm: &VirtualMachine) -> PyResult<f64> {
        pymath::math::atan2(y.into_float(), x.into_float()).map_err(|e| pymath_exception(e, vm))
    }
    #[pyfunction]
    fn cos(x: ArgIntoFloat, vm: &VirtualMachine) -> PyResult<f64> {
        map1_dom(
            x,
            pymath::math::cos,
            |v| format!("expected a finite input, got {}", float_repr(v)),
            vm,
        )
    }
    #[pyfunction]
    fn sin(x: ArgIntoFloat, vm: &VirtualMachine) -> PyResult<f64> {
        map1_dom(
            x,
            pymath::math::sin,
            |v| format!("expected a finite input, got {}", float_repr(v)),
            vm,
        )
    }
    #[pyfunction]
    fn tan(x: ArgIntoFloat, vm: &VirtualMachine) -> PyResult<f64> {
        map1_dom(
            x,
            pymath::math::tan,
            |v| format!("expected a finite input, got {}", float_repr(v)),
            vm,
        )
    }
    #[pyfunction]
    fn degrees(x: ArgIntoFloat) -> f64 {
        pymath::math::degrees(x.into_float())
    }
    #[pyfunction]
    fn radians(x: ArgIntoFloat) -> f64 {
        pymath::math::radians(x.into_float())
    }
    #[pyfunction]
    fn acosh(x: ArgIntoFloat, vm: &VirtualMachine) -> PyResult<f64> {
        map1(x, pymath::math::acosh, vm)
    }
    #[pyfunction]
    fn asinh(x: ArgIntoFloat, vm: &VirtualMachine) -> PyResult<f64> {
        map1(x, pymath::math::asinh, vm)
    }
    #[pyfunction]
    fn atanh(x: ArgIntoFloat, vm: &VirtualMachine) -> PyResult<f64> {
        map1_dom(
            x,
            pymath::math::atanh,
            |v| format!("expected a number between -1 and 1, got {}", float_repr(v)),
            vm,
        )
    }
    #[pyfunction]
    fn cosh(x: ArgIntoFloat, vm: &VirtualMachine) -> PyResult<f64> {
        map1(x, pymath::math::cosh, vm)
    }
    #[pyfunction]
    fn sinh(x: ArgIntoFloat, vm: &VirtualMachine) -> PyResult<f64> {
        map1(x, pymath::math::sinh, vm)
    }
    #[pyfunction]
    fn tanh(x: ArgIntoFloat, vm: &VirtualMachine) -> PyResult<f64> {
        map1(x, pymath::math::tanh, vm)
    }
    #[pyfunction]
    fn erf(x: ArgIntoFloat, vm: &VirtualMachine) -> PyResult<f64> {
        map1(x, pymath::math::erf, vm)
    }
    #[pyfunction]
    fn erfc(x: ArgIntoFloat, vm: &VirtualMachine) -> PyResult<f64> {
        map1(x, pymath::math::erfc, vm)
    }
    #[pyfunction]
    fn gamma(x: ArgIntoFloat, vm: &VirtualMachine) -> PyResult<f64> {
        map1_dom(
            x,
            pymath::math::gamma,
            |v| {
                format!(
                    "expected a noninteger or positive integer, got {}",
                    float_repr(v)
                )
            },
            vm,
        )
    }
    #[pyfunction]
    fn lgamma(x: ArgIntoFloat, vm: &VirtualMachine) -> PyResult<f64> {
        map1(x, pymath::math::lgamma, vm)
    }
    #[pyfunction]
    fn frexp(x: ArgIntoFloat) -> (f64, i32) {
        pymath::math::frexp(x.into_float())
    }
    #[pyfunction]
    fn modf(x: ArgIntoFloat) -> (f64, f64) {
        pymath::math::modf(x.into_float())
    }
    #[pyfunction]
    fn ulp(x: ArgIntoFloat) -> f64 {
        pymath::math::ulp(x.into_float())
    }
    #[pyfunction(name = "fmod")]
    fn py_fmod(x: ArgIntoFloat, y: ArgIntoFloat, vm: &VirtualMachine) -> PyResult<f64> {
        pymath::math::fmod(x.into_float(), y.into_float()).map_err(|e| pymath_exception(e, vm))
    }
    #[pyfunction]
    fn remainder(x: ArgIntoFloat, y: ArgIntoFloat, vm: &VirtualMachine) -> PyResult<f64> {
        pymath::math::remainder(x.into_float(), y.into_float()).map_err(|e| pymath_exception(e, vm))
    }
    #[pyfunction]
    fn hypot(coordinates: PosArgs<ArgIntoFloat, NameCoordinates>) -> f64 {
        pymath::math::hypot(&ArgIntoFloat::vec_into_f64(coordinates.into_vec()))
    }
    #[pyfunction]
    fn dist(p: Vec<ArgIntoFloat>, q: Vec<ArgIntoFloat>, vm: &VirtualMachine) -> PyResult<f64> {
        let (p, q) = (ArgIntoFloat::vec_into_f64(p), ArgIntoFloat::vec_into_f64(q));
        if p.len() != q.len() {
            return Err(vm.new_value_error("both points must have the same number of dimensions"));
        }
        Ok(pymath::math::dist(&p, &q))
    }
    #[pyfunction]
    fn fsum(seq: ArgIterable<ArgIntoFloat>, vm: &VirtualMachine) -> PyResult<f64> {
        let values: Result<Vec<f64>, _> =
            seq.iter(vm)?.map(|r| r.map(|v| v.into_float())).collect();
        pymath::math::fsum(values?).map_err(|e| pymath_exception(e, vm))
    }
    #[pyfunction]
    fn fma(
        x: ArgIntoFloat,
        y: ArgIntoFloat,
        z: ArgIntoFloat,
        vm: &VirtualMachine,
    ) -> PyResult<f64> {
        pymath::math::fma(x.into_float(), y.into_float(), z.into_float()).map_err(|e| match e {
            pymath::Error::EDOM => vm.new_value_error("invalid operation in fma"),
            pymath::Error::ERANGE => vm.new_overflow_error("overflow in fma"),
        })
    }

    #[derive(FromArgs)]
    struct IsCloseArgs {
        #[pyarg(any)]
        a: ArgIntoFloat,
        #[pyarg(any)]
        b: ArgIntoFloat,
        #[pyarg(named, default = 1e-09)]
        rel_tol: ArgIntoFloat,
        #[pyarg(named, default = 0.0)]
        abs_tol: ArgIntoFloat,
    }
    #[pyfunction]
    fn isclose(args: IsCloseArgs, vm: &VirtualMachine) -> PyResult<bool> {
        pymath::math::isclose(
            args.a.into_float(),
            args.b.into_float(),
            Some(args.rel_tol.into_float()),
            Some(args.abs_tol.into_float()),
        )
        .map_err(|_| vm.new_value_error("tolerances must be non-negative"))
    }

    #[pyfunction]
    fn log(x: PyObjectRef, base: OptionalArg<ArgIntoFloat>, vm: &VirtualMachine) -> PyResult<f64> {
        let base = base.into_option().map(|v| v.into_float());
        if let Some(b) = base {
            if b <= 0.0 {
                return Err(
                    vm.new_value_error(format!("expected a positive input, got {}", float_repr(b)))
                );
            }
            if b == 1.0 {
                return Err(vm.new_value_error("math domain error"));
            }
        }
        if let Some(i) = x.downcast_ref::<PyInt>() {
            return pymath::math::log_bigint(i.as_bigint(), base).map_err(|e| match e {
                pymath::Error::EDOM => vm.new_value_error("expected a positive input"),
                _ => pymath_exception(e, vm),
            });
        }
        let val = x.try_float(vm)?.to_f64();
        pymath::math::log(val, base).map_err(|e| match e {
            pymath::Error::EDOM => vm.new_value_error(format!(
                "expected a positive input, got {}",
                float_repr(val)
            )),
            _ => pymath_exception(e, vm),
        })
    }

    #[pyfunction]
    fn trunc(x: PyObjectRef, vm: &VirtualMachine) -> PyResult {
        try_magic(identifier!(vm, __trunc__), vm, &x)
    }
    #[pyfunction]
    fn ceil(x: PyObjectRef, vm: &VirtualMachine) -> PyResult {
        round_op(x, identifier!(vm, __ceil__), f64::ceil, vm)
    }
    #[pyfunction]
    fn floor(x: PyObjectRef, vm: &VirtualMachine) -> PyResult {
        round_op(x, identifier!(vm, __floor__), f64::floor, vm)
    }

    #[derive(FromArgs)]
    struct LdexpArgs {
        #[pyarg(positional)]
        x: Either<PyRef<PyFloat>, PyIntRef>,
        #[pyarg(positional, error_msg = "Expected an int as second argument to ldexp.")]
        i: PyIntRef,
    }
    #[pyfunction]
    fn ldexp(args: LdexpArgs, vm: &VirtualMachine) -> PyResult<f64> {
        let value = match args.x {
            Either::A(f) => f.to_f64(),
            Either::B(z) => try_bigint_to_f64(z.as_bigint(), vm)?,
        };
        pymath::math::ldexp_bigint(value, args.i.as_bigint()).map_err(|e| pymath_exception(e, vm))
    }

    #[derive(FromArgs)]
    struct NextAfterArgs {
        #[pyarg(positional)]
        x: ArgIntoFloat,
        #[pyarg(positional)]
        y: ArgIntoFloat,
        #[pyarg(named, optional)]
        steps: Option<ArgIndex>,
    }
    #[pyfunction]
    fn nextafter(arg: NextAfterArgs, vm: &VirtualMachine) -> PyResult<f64> {
        let steps = match arg.steps {
            Some(s) => {
                let s: i64 = s.into_int_ref().try_to_primitive(vm)?;
                if s < 0 {
                    return Err(vm.new_value_error("steps must be a non-negative integer"));
                }
                Some(s as u64)
            }
            None => None,
        };
        Ok(pymath::math::nextafter(
            arg.x.into_float(),
            arg.y.into_float(),
            steps,
        ))
    }

    #[derive(FromArgs)]
    struct ProdArgs {
        #[pyarg(positional)]
        iterable: ArgIterable<PyObjectRef>,
        #[pyarg(named, optional, py_default = "1")]
        start: OptionalArg<PyObjectRef>,
    }
    #[pyfunction]
    fn prod(args: ProdArgs, vm: &VirtualMachine) -> PyResult<PyObjectRef> {
        let mut acc = args.start.unwrap_or_else(|| vm.ctx.new_int(1).into());
        for item in args.iterable.iter(vm)? {
            let item = item?;
            acc = vm._mul(&acc, &item)?;
        }
        Ok(acc)
    }

    #[pyfunction]
    fn sumprod(
        p: ArgIterable<PyObjectRef>,
        q: ArgIterable<PyObjectRef>,
        vm: &VirtualMachine,
    ) -> PyResult<PyObjectRef> {
        let (mut p_iter, mut q_iter) = (p.iter(vm)?, q.iter(vm)?);
        let mut acc: PyObjectRef = vm.ctx.new_int(0).into();
        // Consecutive float pairs are summed together in extended precision:
        // adding them one by one would round after every step.
        let (mut p_floats, mut q_floats) = (Vec::new(), Vec::new());
        loop {
            let pair = match (p_iter.next(), q_iter.next()) {
                (Some(a), Some(b)) => Some((a?, b?)),
                (None, None) => None,
                _ => return Err(vm.new_value_error("Inputs are not the same length")),
            };
            if let Some((a, b)) = &pair
                && let Some((a, b)) = float_pair(a, b, vm)
            {
                p_floats.push(a);
                q_floats.push(b);
                continue;
            }
            if !p_floats.is_empty() {
                let sum = pymath::math::sumprod(&p_floats, &q_floats)
                    .map_err(|err| pymath_exception(err, vm))?;
                let sum: PyObjectRef = vm.ctx.new_float(sum).into();
                acc = vm._add(&acc, &sum)?;
                p_floats.clear();
                q_floats.clear();
            }
            let Some((a, b)) = pair else {
                return Ok(acc);
            };
            let prod = vm._mul(&a, &b)?;
            acc = vm._add(&acc, &prod)?;
        }
    }

    /// The values of a float/float or float/int pair. Subclasses are left out,
    /// for they may define their own arithmetic.
    fn float_pair(a: &PyObject, b: &PyObject, vm: &VirtualMachine) -> Option<(f64, f64)> {
        let int_type = vm.ctx.types.int_type;
        if a.class().is(int_type) && b.class().is(int_type) {
            return None;
        }
        let value = |x: &PyObject| match x.downcast_ref_if_exact::<PyFloat>(vm) {
            Some(float) => Some(float.to_f64()),
            None => x
                .downcast_ref_if_exact::<PyInt>(vm)
                .and_then(|int| try_bigint_to_f64(int.as_bigint(), vm).ok()),
        };
        Some((value(a)?, value(b)?))
    }

    #[pyfunction]
    fn isqrt(n: ArgIndex, vm: &VirtualMachine) -> PyResult<BigInt> {
        pymath::math::integer::isqrt(n.into_int_ref().as_bigint())
            .map_err(|_| vm.new_value_error("isqrt() argument must be nonnegative"))
    }
    #[pyfunction]
    fn gcd(args: PosArgs<ArgIndex, NameIntegers>) -> BigInt {
        let ints: Vec<_> = args
            .into_vec()
            .into_iter()
            .map(|x| x.into_int_ref())
            .collect();
        let refs: Vec<_> = ints.iter().map(|x| x.as_bigint()).collect();
        pymath::math::integer::gcd(&refs)
    }
    #[pyfunction]
    fn lcm(args: PosArgs<ArgIndex, NameIntegers>) -> BigInt {
        let ints: Vec<_> = args
            .into_vec()
            .into_iter()
            .map(|x| x.into_int_ref())
            .collect();
        let refs: Vec<_> = ints.iter().map(|x| x.as_bigint()).collect();
        pymath::math::integer::lcm(&refs)
    }
    #[pyfunction]
    fn factorial(n: ArgIndex, vm: &VirtualMachine) -> PyResult<BigInt> {
        let n = n.into_int_ref();
        if n.as_bigint().is_negative() {
            return Err(vm.new_value_error("factorial() not defined for negative values"));
        }
        let n: i64 = n.try_to_primitive(vm).map_err(|_| {
            vm.new_overflow_error("factorial() argument should not exceed 9223372036854775807")
        })?;
        pymath::math::integer::factorial(n)
            .map(Into::into)
            .map_err(|_| vm.new_value_error("factorial() not defined for negative values"))
    }

    #[derive(FromArgs)]
    struct PermArgs {
        #[pyarg(positional)]
        n: ArgIndex,
        #[pyarg(positional, optional)]
        k: Option<ArgIndex>,
    }
    #[pyfunction]
    fn perm(args: PermArgs, vm: &VirtualMachine) -> PyResult<BigInt> {
        let Some(k) = args.k else {
            return factorial(args.n, vm);
        };
        let (n_int, k_int) = (args.n.into_int_ref(), k.into_int_ref());
        let (n_big, k_big) = (n_int.as_bigint(), k_int.as_bigint());
        if n_big.is_negative() || k_big.is_negative() {
            return Err(vm.new_value_error("perm() arguments must be non-negative integers"));
        }
        if k_big > n_big {
            return Ok(BigInt::from(0u8));
        }
        let ki = k_big
            .to_i64()
            .ok_or_else(|| vm.new_overflow_error(format!("k must not exceed {}", i64::MAX)))?
            as u64;
        if let Some(ni) = n_big.to_i64()
            && ni >= 0
            && ki > 1
        {
            return pymath::math::integer::perm(ni, Some(ki as i64))
                .map(Into::into)
                .map_err(|_| vm.new_value_error("perm() error"));
        }
        Ok(pymath::math::perm_bigint(n_big, ki).into())
    }

    #[pyfunction]
    fn comb(n: ArgIndex, k: ArgIndex, vm: &VirtualMachine) -> PyResult<BigInt> {
        let (n_int, k_int) = (n.into_int_ref(), k.into_int_ref());
        let (n_big, k_big) = (n_int.as_bigint(), k_int.as_bigint());
        if n_big.is_negative() || k_big.is_negative() {
            return Err(vm.new_value_error("comb() arguments must be non-negative integers"));
        }
        let diff = n_big - k_big;
        if diff.is_negative() {
            return Ok(BigInt::from(0u8));
        }
        let eff = if &diff < k_big { &diff } else { k_big };
        let ki = eff.to_i64().ok_or_else(|| {
            vm.new_overflow_error(format!("min(n - k, k) must not exceed {}", i64::MAX))
        })?;
        if let Some(ni) = n_big.to_i64()
            && ni >= 0
            && ki > 1
        {
            return pymath::math::integer::comb(ni, ki)
                .map(Into::into)
                .map_err(|_| vm.new_value_error("comb() error"));
        }
        Ok(pymath::math::comb_bigint(n_big, ki as u64).into())
    }
}
