#![allow(dead_code)]

//! Minimal CELT FFT primitives for decoder path.
//!
//! This module intentionally implements only the inverse transform behavior
//! needed by the decoder. It follows the libopus scaling convention where the
//! inverse FFT is unscaled and the forward path applies `1/N`.

use core::f32::consts::PI;
use std::cell::RefCell;
use std::sync::Arc;

use rustfft::num_complex::Complex;
use rustfft::{Fft, FftPlannerScalar};

/// Complex number used by CELT FFT/MDCT primitives.
#[derive(Debug, Clone, Copy, PartialEq)]
pub(crate) struct Complex32 {
    /// Real component.
    pub re: f32,
    /// Imaginary component.
    pub im: f32,
}

impl Complex32 {
    /// Create a complex value from real and imaginary parts.
    ///
    /// Params: `re` is the real component, `im` is the imaginary component.
    /// Returns: a new `Complex32`.
    pub const fn new(re: f32, im: f32) -> Self {
        Self { re, im }
    }
}

/// Inverse-only FFT plan for CELT decoder usage.
#[derive(Debug, Clone)]
pub(crate) struct KissFft {
    nfft: usize,
    inv_twiddles: Vec<Complex32>,
}

impl KissFft {
    /// Build an inverse FFT plan with runtime twiddle generation.
    ///
    /// Params: `nfft` is the FFT size.
    /// Returns: a plan containing precomputed inverse twiddles.
    pub fn new(nfft: usize) -> Self {
        let mut inv_twiddles = Vec::with_capacity(nfft);
        for k in 0..nfft {
            let phase = 2.0 * PI * (k as f32) / (nfft as f32);
            inv_twiddles.push(Complex32::new(phase.cos(), phase.sin()));
        }
        Self { nfft, inv_twiddles }
    }

    /// Return FFT size configured in this plan.
    ///
    /// Params: none.
    /// Returns: number of points in the transform.
    pub fn len(&self) -> usize {
        self.nfft
    }

    /// Compute unscaled inverse FFT.
    ///
    /// Params: `input` is frequency-domain complex spectrum, `output` is
    /// destination time-domain buffer and must have length `self.len()`.
    /// Returns: `Ok(())` on success, otherwise a static validation error.
    pub fn ifft(&self, input: &[Complex32], output: &mut [Complex32]) -> Result<(), &'static str> {
        if input.len() != self.nfft || output.len() != self.nfft {
            return Err("kiss_fft length mismatch");
        }
        for out in output.iter_mut() {
            *out = Complex32::new(0.0, 0.0);
        }
        for (n, out) in output.iter_mut().enumerate() {
            let mut acc_re = 0.0f32;
            let mut acc_im = 0.0f32;
            for (k, xk) in input.iter().enumerate() {
                let tw = self.inv_twiddles[(k * n) % self.nfft];
                acc_re += xk.re * tw.re - xk.im * tw.im;
                acc_im += xk.re * tw.im + xk.im * tw.re;
            }
            *out = Complex32::new(acc_re, acc_im);
        }
        Ok(())
    }

    /// Compute unscaled forward FFT.
    ///
    /// Params: `input` is time-domain complex vector, `output` is destination
    /// frequency-domain buffer and must have length `self.len()`.
    /// Returns: `Ok(())` on success, otherwise a static validation error.
    pub fn fft(&self, input: &[Complex32], output: &mut [Complex32]) -> Result<(), &'static str> {
        if input.len() != self.nfft || output.len() != self.nfft {
            return Err("kiss_fft length mismatch");
        }
        for out in output.iter_mut() {
            *out = Complex32::new(0.0, 0.0);
        }
        for (n, out) in output.iter_mut().enumerate() {
            let mut acc_re = 0.0f32;
            let mut acc_im = 0.0f32;
            for (k, xk) in input.iter().enumerate() {
                let tw = self.inv_twiddles[(k * n) % self.nfft];
                // Conjugate inverse twiddle gives forward phase.
                acc_re += xk.re * tw.re + xk.im * tw.im;
                acc_im += -xk.re * tw.im + xk.im * tw.re;
            }
            *out = Complex32::new(acc_re, acc_im);
        }
        Ok(())
    }
}

/// Compute forward DFT on flat interleaved complex buffers.
///
/// Params: `input`/`output` are `[re0, im0, re1, im1, ...]` and `n` is the
/// number of complex samples.
/// Returns: nothing; writes the forward transform to `output`.
pub(crate) fn flat_fft_forward(input: &[f32], output: &mut [f32], n: usize) {
    assert!(input.len() >= 2 * n && output.len() >= 2 * n);
    // Patched for the Tastr engine: a real FFT, in f64 as the plain DFT it replaces was, with one plan and its
    // buffers per size and thread (vendor/opus-decoder/README.md). The scalar planner never picks code by CPU, so
    // native and WebAssembly builds do the same operations in the same order.
    struct Plan {
        fft: Arc<dyn Fft<f64>>,
        buf: Vec<Complex<f64>>,
        scratch: Vec<Complex<f64>>,
    }
    std::thread_local! {
        static PLANS: RefCell<Vec<Plan>> = const { RefCell::new(Vec::new()) };
    }
    PLANS.with(|p| {
        let mut plans = p.borrow_mut();
        let i = plans
            .iter()
            .position(|p| p.buf.len() == n)
            .unwrap_or_else(|| {
                let fft = FftPlannerScalar::new().plan_fft_forward(n);
                let zero = Complex::new(0.0, 0.0);
                let scratch = vec![zero; fft.get_inplace_scratch_len()];
                plans.push(Plan {
                    fft,
                    buf: vec![zero; n],
                    scratch,
                });
                plans.len() - 1
            });
        let Plan { fft, buf, scratch } = &mut plans[i];
        for (c, x) in buf.iter_mut().zip(input.chunks_exact(2)) {
            *c = Complex::new(x[0] as f64, x[1] as f64);
        }
        fft.process_with_scratch(buf, scratch);
        for (y, c) in output.chunks_exact_mut(2).zip(buf.iter()) {
            y[0] = c.re as f32;
            y[1] = c.im as f32;
        }
    });
}

#[cfg(test)]
mod tests {
    use super::{Complex32, KissFft, flat_fft_forward};
    use core::f32::consts::PI;

    /// Compute libopus-style forward DFT with `1/N` scaling for tests.
    ///
    /// Params: `input` is time-domain complex vector.
    /// Returns: scaled frequency-domain vector.
    fn forward_scaled(input: &[Complex32]) -> Vec<Complex32> {
        let n = input.len();
        let mut out = vec![Complex32::new(0.0, 0.0); n];
        for (k, yk) in out.iter_mut().enumerate() {
            let mut acc_re = 0.0f32;
            let mut acc_im = 0.0f32;
            for (n_idx, xn) in input.iter().enumerate() {
                let phase = -2.0 * PI * (k as f32) * (n_idx as f32) / (n as f32);
                let c = phase.cos();
                let s = phase.sin();
                acc_re += xn.re * c - xn.im * s;
                acc_im += xn.re * s + xn.im * c;
            }
            *yk = Complex32::new(acc_re / (n as f32), acc_im / (n as f32));
        }
        out
    }

    #[test]
    fn ifft_roundtrip_matches_input() {
        let n = 60usize;
        let fft = KissFft::new(n);
        let mut input = Vec::with_capacity(n);
        for i in 0..n {
            let t = i as f32 / n as f32;
            input.push(Complex32::new(
                (2.0 * PI * 3.0 * t).sin(),
                (2.0 * PI * 5.0 * t).cos(),
            ));
        }
        let freq = forward_scaled(&input);
        let mut recon = vec![Complex32::new(0.0, 0.0); n];
        fft.ifft(&freq, &mut recon).expect("ifft must succeed");
        for (a, b) in input.iter().zip(recon.iter()) {
            assert!(
                (a.re - b.re).abs() < 2e-5,
                "re mismatch: {} vs {}",
                a.re,
                b.re
            );
            assert!(
                (a.im - b.im).abs() < 2e-5,
                "im mismatch: {} vs {}",
                a.im,
                b.im
            );
        }
    }

    /// The FFT gives what the plain DFT gives, at every size the decoder uses (a quarter of the MDCT size, for frames
    /// of 2.5 to 20 ms), also when the sizes alternate as they do between long and short blocks.
    #[test]
    fn flat_fft_matches_the_plain_dft() {
        for n in [480usize, 60, 240, 120, 60, 480] {
            let input: Vec<f32> = (0..2 * n)
                .map(|i| ((i * i * 7 + 3 * i) % 1000) as f32 / 500.0 - 1.0)
                .collect();
            let mut out = vec![0.0f32; 2 * n];
            flat_fft_forward(&input, &mut out, n);
            for k in 0..n {
                let (mut re, mut im) = (0.0f64, 0.0f64);
                for j in 0..n {
                    let angle = -2.0 * core::f64::consts::PI * ((k * j) % n) as f64 / n as f64;
                    let (s, c) = angle.sin_cos();
                    let (a, b) = (input[2 * j] as f64, input[2 * j + 1] as f64);
                    re += a * c - b * s;
                    im += a * s + b * c;
                }
                assert!(
                    (out[2 * k] as f64 - re).abs() < 1e-5,
                    "n {n} bin {k}: {} vs {re}",
                    out[2 * k]
                );
                assert!(
                    (out[2 * k + 1] as f64 - im).abs() < 1e-5,
                    "n {n} bin {k}: {} vs {im}",
                    out[2 * k + 1]
                );
            }
        }
    }
}
