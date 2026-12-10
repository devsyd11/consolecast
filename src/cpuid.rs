//! libchiaki's gf-complete (erasure coding) is built with clang-cl, which
//! emits `__cpuidex` as an ordinary function call instead of the MSVC
//! intrinsic. Provide it so the linker is happy.

#[cfg(all(windows, target_arch = "x86_64"))]
#[unsafe(no_mangle)]
pub unsafe extern "C" fn __cpuidex(info: *mut i32, leaf: i32, subleaf: i32) {
    let r = core::arch::x86_64::__cpuid_count(leaf as u32, subleaf as u32);
    unsafe {
        *info.add(0) = r.eax as i32;
        *info.add(1) = r.ebx as i32;
        *info.add(2) = r.ecx as i32;
        *info.add(3) = r.edx as i32;
    }
}
