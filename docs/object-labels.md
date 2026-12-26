# Object labels on the recording computer

Choose **Settings → Object labels**, select a camera that records motion, check **Classify motion on this camera** and choose **Apply**. The recorder applies the change without restarting. If it is busy, the controls stay locked until the request finishes and the viewer checks the saved setting. Reopen the page to check its last result. To turn it off, clear the checkbox and apply again. Pending samples for that camera are discarded. A frame already being processed can finish, but its result is discarded.

After the next trigger, wait for the clip to finish. In **Events**, press **F5** to refresh. The type menu offers **Person**, **Vehicle** and **Animal** when those labels are present. An event may match several types. Choose **All types** to see unlabeled motion too.

The confidence threshold starts at 45%. Raise it to see fewer uncertain labels or lower it to catch weaker signals. Changes apply to new clips. Scores are the strongest observations above the threshold in each event. A parked car, an animal sitting still or a passerby in the background can all earn labels. The detector does not identify individuals or decide what moved.

## What runs

* The recorder submits up to three trigger frames per saved motion clip. The frames stay on this computer. The worker starts on demand and releases the GPU after two minutes idle. It releases the GPU earlier if the recorder falls behind and the result queue fills. The pending result stays in order.
* Frame extraction uses FFmpeg on the CPU. Each decoder has a 768 MiB address-space limit. If a frame cannot be decoded within that limit, the recording stays available without that score. Object classification uses NVIDIA CUDA with CPU fallback disabled. The viewer can use any supported video decoder independently.
* If a camera moves too briefly, the queue fills or GPU analysis fails, events may have no labels. Saving footage and sending motion alerts work independently. Nothing goes back through older clips.
* The local archive holds settings tied to the configured stream and scores tied to each saved clip. The desktop shows labels. Existing web permissions do not grant access to them.

## Optional Linux installation

Use a trusted model and runtime you have permission to use. Kestrel does not download or bundle either. Skip this section for motion recording without object labels.

1. Install the Rust binaries together with `tools/install-desktop.sh`. The recorder looks for `kestrel-objects` beside its own executable. Provide `/usr/bin/ffmpeg`, `/usr/bin/prlimit` (from `util-linux`) and a CUDA-capable NVIDIA driver.
2. Supply a single-file YOLOv9-compatible ONNX model with one RGB float32 input of shape `[1,3,320,320]`, normalized to 0–1 with letterboxing. The output must be one float32 tensor of shape `[1,84,2100]` with four geometry rows followed by 80 COCO class probabilities. Exports with built-in non-maximum suppression use a different layout.
3. On Ubuntu 24.04 or Linux Mint 22, install the virtual environment prerequisite with `sudo apt install python3-venv`.
4. Run these commands as the recorder user. Substitute the absolute path of your model in the last line. Allow several gigabytes for the CUDA libraries.

```sh
python3 -m venv "$HOME/.cache/kestrel-ort"
python="$HOME/.cache/kestrel-ort/bin/python"
"$python" -m pip install --only-binary=:all: 'onnxruntime-gpu[cuda,cudnn]==1.26.0'
site=$("$python" -c 'import sysconfig; print(sysconfig.get_path("purelib"))')
tools/install-object-runtime.sh "$site" /path/to/model.onnx
```

The helper copies the model and native libraries to `$XDG_DATA_HOME/kestrel/objects` (normally `~/.local/share/kestrel/objects`). It refuses to overwrite an existing directory. The worker loads these libraries privately and runs without Python. Ensure a service uses the same data directory and can read the files and access the GPU.

If **Apply** reports an unavailable worker, check the installation paths. If the archive cannot supply motion samples, its motion table uses an older or customized format. Kestrel leaves that table intact. You can disable a previously saved policy and keep recording motion.

Saving a policy checks the installation files and archive format. Actual inference starts after motion. If the recorder later reports **Check GPU, model and decoder**, check the driver, available GPU memory, runtime, model shape and FFmpeg.
