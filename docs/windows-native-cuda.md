# Native Windows CUDA pilot gate

BurnCloud Node's Windows GGUF path is native x86-64 Windows. WSL, Docker,
and virtualization are not prerequisites. Any future optional container isolation
would need a separate Rust virtual-machine design and its own acceptance;
it is not part of the GGUF inference path.

## What this compile-only preflight verifies

* Explicit Windows Server 2022 GitHub-hosted CPU runner, pinned Rust 1.92.0,
  native VS 2022 x64 v143 compiler tools and Ninja; no NVIDIA driver installation.
  Windows Server 2025's floating label has moved to VS 2026; CUDA 13.0.2's
  verified host header rejects MSVC 19.50 or newer. Check the compatible
  installed VS version before downloading the SDK; never bypass the check.
* Pinned NVIDIA 13.0.2 official Windows SDK ZIP manifest, exact digest and size,
  safe case-insensitive ZIP extraction, isolated build-only toolkit, licenses
  kept locally. No executable or NVIDIA DLL distribution.
* Real `cargo build --locked --release --features cuda`, native SM86 cubins
  (RTX 3060), actual CMake configuration, Windows PE dependency inspection,
  and executable SHA-256.
* This job does **not** run GPU inference and does **not** assert that the
  software is installable, stable or ready to release on a customer's PC.

## Physical GPU pilot remains a separate gate

Use a clean isolated Windows test directory and a verified CPU control and CUDA
EXE, exact GGUF weight hashes, licensed runtime DLLs and the already installed
NVIDIA driver. Do not modify the Windows business host, global PATH, driver,
or reboot it. Test initialization, positive text and embedding inference,
strict no-fallback GPU request, model unload and recovery. Record backend offload
from the actual process and PID-correlated Windows GPU Engine and dedicated/shared
GPU memory during load, inference and unload. Device-wide memory alone is not
proof of process offload; under WDDM nvidia-smi may report process memory as N/A.
The read-only `scripts/windows-gpu-telemetry.ps1` sampler requires the candidate
EXE path, target PID and start time; it filters the WDDM classes to that PID,
rechecks identity after sampling, and distinguishes missing rows from zero.
Its offline tests mock CIM and process identity only. The physical RTX 3060
host exposes the GPUEngine and GPUProcessMemory CIM classes and required
UtilizationPercentage, RunningTime, DedicatedUsage and SharedUsage fields.
Adapter identity, actual workload samples and exact candidate acceptance remain
separate. No claim of physical GPU acceptance should be made without those
actual results.

References: [NVIDIA CUDA 13.0.2 Windows installation](https://docs.nvidia.com/cuda/archive/13.0.2/cuda-installation-guide-microsoft-windows/index.html),
[GitHub Windows Server 2022 runner inventory](https://github.com/actions/runner-images/blob/main/images/windows/Windows2022-Readme.md),
[NVIDIA nvidia-smi](https://docs.nvidia.com/deploy/nvidia-smi/index.html),
[Microsoft developer PowerShell](https://learn.microsoft.com/en-us/visualstudio/ide/reference/command-prompt-powershell).
