//! The supported optimized x86-64 inference baseline must be detected by
//! baseline Rust code before entering native ggml. A missing CPUID/OS feature
//! otherwise makes the process receive SIGILL even during ggml_cpu_init.
use anyhow::Result;

#[cfg(target_arch = "x86_64")]
fn check_features(features: [(&str, bool); 6]) -> Result<()> {
    let missing: Vec<_> = features
        .into_iter()
        .filter_map(|(name, available)| (!available).then_some(name))
        .collect();
    anyhow::ensure!(
        missing.is_empty(),
        "unsupported x86-64 inference CPU: missing {} (requires SSE4.2, AVX, AVX2, FMA, F16C and BMI2 with OS support)",
        missing.join(", ")
    );
    Ok(())
}

pub fn require_inference_cpu() -> Result<()> {
    #[cfg(target_arch = "x86_64")]
    check_features([
        ("SSE4.2", std::is_x86_feature_detected!("sse4.2")),
        ("AVX", std::is_x86_feature_detected!("avx")),
        ("AVX2", std::is_x86_feature_detected!("avx2")),
        ("FMA", std::is_x86_feature_detected!("fma")),
        ("F16C", std::is_x86_feature_detected!("f16c")),
        ("BMI2", std::is_x86_feature_detected!("bmi2")),
    ])?;
    Ok(())
}

#[cfg(all(test, target_arch = "x86_64"))]
mod tests {
    use super::check_features;

    #[test]
    fn requires_all_six_features() {
        let names = ["SSE4.2", "AVX", "AVX2", "FMA", "F16C", "BMI2"];
        assert!(check_features(names.map(|name| (name, true))).is_ok());
        for missing in names {
            let failure = check_features(names.map(|name| (name, name != missing)))
                .unwrap_err()
                .to_string();
            assert!(failure.starts_with(&format!(
                "unsupported x86-64 inference CPU: missing {missing} ("
            )));
        }
        let all_missing = check_features(names.map(|name| (name, false)))
            .unwrap_err()
            .to_string();
        assert!(all_missing.contains("missing SSE4.2, AVX, AVX2, FMA, F16C, BMI2"));
    }
}
