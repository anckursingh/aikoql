# Running the models on a GPU

AIKOQL's three local models (the embedder, the reranker and the entity tagger) run on the CPU by default. A build with GPU
support can run them on an NVIDIA GPU (CUDA) or an Apple GPU (Metal). The default release binary stays CPU-only and portable;
GPU builds are opt-in.

| | |
|---|---|
| Choose the device | `--device auto\|cpu\|cuda\|metal`, `[embedding].device` in the TOML, or `AIKOQL_DEVICE` (default `auto`) |
| `auto` | the GPU when the build has GPU support and the machine has a GPU, otherwise the CPU; it never fails |
| `cuda` / `metal` | exactly that GPU; a build or machine that cannot provide it is an error that says why, never a quiet fall back |
| Where it applies | `serve` and `ingest-dir` (bulk indexing); `aikoql model bench` checks a device |

## Build for an NVIDIA GPU (Windows or Linux)

You need: an NVIDIA driver, the [CUDA Toolkit](https://developer.nvidia.com/cuda-downloads) (12.x; it provides `nvcc`), and on
Windows the Visual Studio Build Tools (MSVC) with the "Desktop development with C++" workload. Build from the
"x64 Native Tools Command Prompt for VS" so `cl.exe` is on the path.

```bat
nvidia-smi --query-gpu=name,compute_cap --format=csv      :: e.g. "NVIDIA GeForce RTX 3050 Laptop GPU, 8.6"
set CUDA_COMPUTE_CAP=86                                    :: the number without the dot (7.5 -> 75, 8.6 -> 86, 8.9 -> 89)
cargo build --release -p aikoql --features cuda
target\release\aikoql model install                        :: the default models, about 424 MB
target\release\aikoql model bench --device cuda            :: correctness and speed on your card
target\release\aikoql serve .\db --device cuda
```

The three models are about 0.45 GB of weights in 32-bit floats, so a 4 GB card has room for them and for their work space.
To use a particular card on a machine with several, set `CUDA_VISIBLE_DEVICES`; AIKOQL uses the first one it sees.

## Build for an Apple GPU

`cargo build --release -p aikoql --features metal`, then `aikoql model bench --device metal`.

## Check that it works: `aikoql model bench`

`aikoql model bench [--device D] [--model-dir DIR] [--runs N]` loads each installed model on the CPU and on the device, times
it (the median of N runs) and checks that the device gives the same answers as the CPU: the embedding must point the same way
(cosine above 0.999), the reranker must rank the same (or differ by under 0.05), and the tagger must find the same entities
for five varied texts, repeated; finally all three models run at once on separate threads, as the server runs them, and every
model's output is checked against the CPU's. It exits 1 on a mismatch. The last checks exist because of a real bug: on Metal, models
sharing the device from several threads gave wrong entities until each model took turns.

## Limits

- **One model runs on the GPU at a time.** The server uses all three models from several threads (a background embedder, request-path
  tagging and reranking); overlapping them corrupted results on Metal, so a process-wide lock makes them take turns. A query that
  needs the embedder while the GPU is busy falls back to keywords, as it does when the model is busy on the CPU.
- **CUDA has not been run by the author: your RTX is its first real test.** AIKOQL's own code is shared with the Metal path, which
  was tested, but candle's CUDA kernels are separate code, and the one GPU bug found so far (models overlapping on one device) was
  specific to the Metal backend. Run `model bench --device cuda` and paste the whole output, including any error.
- A GPU helps most with the reranker (30 passages per search) and bulk indexing; a single small embedding gains little because
  moving data to the card costs about as much as the work.
- Weights stay in 32-bit floats; half precision is not used.
