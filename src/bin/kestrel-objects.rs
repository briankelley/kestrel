//! A crash or a GPU driver reset here must not take down the recorder.
//! The parent supplies letterboxed RGB frames over a private socket. This
//! process never opens camera profiles, streams, or recording databases.
use anyhow::{ensure, Context, Result};
use ort::{
    ep::{cuda::ConvAlgorithmSearch, CUDA},
    session::Session,
    value::Tensor,
};
use std::io::{self, Read, Write};
use std::path::Path;

const PIXELS: usize = 320 * 320;
const BOXES: usize = 2100;

// COCO / YOLO output rows are xywh, followed by 80 class probabilities.
// Keep the strongest evidence per family. No counting or identity tracking.
fn scores(shape: &[i64], values: &[f32]) -> Result<[u8; 3]> {
    ensure!(
        shape == [1, 84, BOXES as i64] && values.len() == 84 * BOXES,
        "Unsupported model output"
    );
    let mut out = [0u8; 3];
    for (class, row) in values.as_chunks::<BOXES>().0.iter().skip(4).enumerate() {
        let category = match class {
            0 => 0,       // person
            1..=8 => 1,   // bicycle through boat
            14..=23 => 2, // bird through giraffe
            _ => continue,
        };
        for &v in row {
            ensure!((0.0..=1.0).contains(&v), "Invalid probability");
            out[category] = out[category].max((100.0 * v).round() as u8);
        }
    }
    Ok(out)
}

fn classify(session: &mut Session, frame: &[u8]) -> Result<[u8; 3]> {
    let mut chw = vec![0f32; PIXELS * 3];
    for (i, rgb) in frame.as_chunks::<3>().0.iter().enumerate() {
        for channel in 0..3 {
            chw[channel * PIXELS + i] = f32::from(rgb[channel]) / 255.;
        }
    }
    let input = Tensor::from_array(([1usize, 3, 320, 320], chw))?;
    let output = session.run(ort::inputs![input])?;
    ensure!(output.len() == 1, "Expected a single object output");
    let (shape, values) = output[0].try_extract_tensor::<f32>()?;
    scores(shape, values)
}

fn run(dir: &Path) -> Result<()> {
    ensure!(dir.is_absolute(), "Use an absolute runtime directory");
    let env = ort::init_from(dir.join("libonnxruntime.so"))?
        .with_telemetry(false)
        .build()?;
    let cuda = CUDA::default()
        .with_memory_limit(512 * 1024 * 1024)
        .with_conv_algorithm_search(ConvAlgorithmSearch::Heuristic)
        .build()
        .error_on_failure();
    let mut session = Session::builder(&env)?
        .with_intra_threads(1)
        .map_err(|e| anyhow::anyhow!(e.to_string()))?
        .with_execution_providers([cuda])
        .map_err(|e| anyhow::anyhow!(e.to_string()))?
        .with_disable_cpu_fallback()
        .map_err(|e| anyhow::anyhow!(e.to_string()))?
        .commit_from_file(dir.join("model.onnx"))?;
    let mut frame = vec![0; PIXELS * 3];
    // Validate both provider and output format before reporting readiness.
    classify(&mut session, &frame)?;
    let mut input = io::stdin().lock();
    let mut output = io::stdout().lock();
    output.write_all(b"KOB1")?;
    output.flush()?;
    while input.read(&mut frame[..1])? != 0 {
        input.read_exact(&mut frame[1..])?;
        output.write_all(&classify(&mut session, &frame)?)?;
        output.flush()?;
    }
    Ok(())
}

fn main() -> Result<()> {
    let dir = std::env::args_os()
        .nth(1)
        .context("Kestrel GPU worker requires its runtime directory")?;
    run(Path::new(&dir))
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn family_scores_ignore_non_targets_and_box_coordinates() {
        let mut v = vec![0.; 84 * BOXES];
        v[0] = 123.;
        for (class, score) in [
            (0, 0.675),
            (2, 0.57),
            (7, 0.91),
            (13, 0.99),
            (14, 0.73),
            (23, 0.55),
            (24, 1.),
        ] {
            v[(class + 4) * BOXES + 13] = score;
        }
        let shape = [1, 84, BOXES as i64];
        assert_eq!(scores(&shape, &v).unwrap(), [68, 91, 73]);
        assert!(scores(&[1, 84, 6400], &v).is_err());
        v[BOXES * 4] = f32::NAN;
        assert!(scores(&shape, &v).is_err());
    }
}
