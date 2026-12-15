# vqw2-6c5f8d09-cloud

Tau 6c5f8d09408433d7699fc0b031c849e03e5aaa15; Monty aa66b37e5c3a8a10785b8670800dd39d46a7bd6e. `hashes` gives binary and worker SHA-256 by arm. See methods.md for grader and route details. The schedule is planned order; trials.csv is authoritative for completed slots.
Per-attempt relay: shared across all connections from relay creation, before sandbox startup; expires at shutdown or 130 seconds. Up to 48 connections and 16 MiB in each direction total. Separate invocation timeout 120 s, soft stop $4 at completed slots.
Table totals: correct, strict, clean_tools (no outer error), recovered (correct despite outer errors), errors (non-OK outer calls). Other metrics are per-attempt means, omitting blanks. ui_turns = user-facing outer turns; requests = provider inference attempts; wire = recorded request captures. Fresh and cached input and output are total tokens per trial. first_sent = first fresh + cached tokens. First-cache sensitivity reprices only first-request cached input as fresh. USD nominal, not billed; fresh/cached/output per million Terra 1/.05/5, Sol 2/.1/10, Astra 8/.4/40. Missing usage means lower bounds. Nested shell/patch dispatches are observed, not guaranteed successes. Overlap, cross and action_s only summarized within task. See methods for details.
Shell check: Astra01: 1 canonical gpt_shell starts = nested_shells = sum(shell_dispatches).

SHA-256 of each bundled file except this manifest:

```
e62c16923cb4e17a6b64e59f22b4782ccf5d9b9ae5b5eab0cb9269bcd4ea45a2  A.md
21e611023543b61f3b0852a1c4c9edf147e6060215af5f0fd4fa8c133c7252b2  AB.md
8d32ed77d8248b83862eb6dab02fea83e13e922b166d644fed202a237424cfb7  AC.md
79926b4178f5278b5d05aa44a1e5db42e84833b3e017e9872e883d4a5ce0b7b5  B.md
128af9a0ff00b5113124aa88da84f58da08a9adaf489c259695ceadf5cc11ee0  C.md
6f9b1f62667fca95d245d9893dd4206731486b51b47fa91a0db954a548bd019b  README.md
de2658b1bb50664177ceb402455fcbc303fb2fa71a6717582db1dca7a7c8747f  S.md
c9bd6437da99f91b23d508ed65b31a59f4f335ca6e4a96e8e559d8bb252d7caf  by-model.md
fdc661f34c14b13b12a428e12d64c17f2ec869dfeeaf5a1c8fd62ca1ee68b969  by-task.md
c3626fa8c1904c11813e66f0c48e045e139730930280763c2dd249aa31c131b5  calls.csv
7db3a110ec1b6ced91ff5c196383c3709ec16f0b6b142924e7e530d67eba0880  deploy.txt
80c7dc5aea193a0857738218d859edb26846a06eebcca89f493a43bdf1b38df5  digest.txt
dee77cab06d5f25f45af6f4c82c60516a41fc3d08e24b65bd75b27149201e0e4  hashes
5940ce23862c6804b35652f5fc95ebc974d14ba9898711aff82a26af6a2ee804  helper.txt
157b2a9c5823c5e2e3de9c13173aaa7408fb2ec2c23006a8b4fd506f802786b3  lookup.txt
16029221af487ce302771a31a993dd69348e222a0b3d4c9dcc15264aa12f08aa  methods.md
773d1146af50cef9da2f2e07783ce9bfcbb819d520c091108d6e5ffa7a2cb4a7  requests.csv
649c9b391ab8884b2357f2ccae1e09dbf196269ce395c505e464b3dbb421adbf  schedule
003fd311ea06649d6da10561921db33469829cd2144381dc9d529832ca61767f  stream.txt
848674a97bb6ac1ee21df7d3c24cc3e8859e780fab24de2230e177c6089fe526  trials.csv
97ed99fc9c6f7b6eadb8bff4987c3799ef1225fc748ab72ff943d4204a6b71a1  AC.patch
```
