"""Compare Starx's own model runtime against llama.cpp, on the real weights.

`crates/starx-infer` is a GGUF reader, the quantised arithmetic, a llama
forward pass and a tokeniser, written for this project so that the image does
not have to ship somebody else's runtime. It has unit tests, and unit tests
cannot answer the only question that matters here: **given the same file and
the same prompt, does it produce the same tokens as the implementation
everyone else uses?**

So this runs both and reads the answers side by side.

    python3 scripts/infer-check.py                  # the default prompts
    python3 scripts/infer-check.py --model M        # a different .gguf
    python3 scripts/infer-check.py --prompt "..."   # one of your own

Greedy decoding on both sides -- temperature 0, one seed -- because a
comparison of two samplers is a comparison of two random number generators.
With temperature 0 the next token is a fact about the weights and the
arithmetic, and any divergence is a real difference between the two
implementations rather than noise.

Both sides are asked over HTTP, in the OpenAI-compatible shape, on their own
port. That is deliberate: it is the same path `starx-model.service` and the
assistant panel use, so this measures the thing that will actually ship rather
than a convenient library call next to it. It also puts both chat templates
under test -- the tokeniser can be perfect and the answer still wrong if the
prompt is assembled differently, and that failure looks exactly like a broken
model.

The first question is then asked a second time, after the others. Our runtime
keeps its key/value cache between requests and reuses whatever prefix a new
prompt shares with the last, so an answer can depend on what was asked before
it — and a stale cache entry produces fluent, plausible, *different* text
rather than an error. Asking twice is the only way that shows up.

A divergence does not on its own mean a fault, and the difference is measured
here rather than left to whoever reads the output. Decoding is greedy, so one
flipped token changes the context every later token is chosen from: a near-tie
between two nearly-equal logits and a genuinely wrong forward pass both end in
answers that disagree nearly everywhere.

What separates them is how close the position was. llama.cpp reports the
alternatives it chose between, so where the two answers part company there is a
margin in nats — how much it preferred its own token to the one we took. Under
`TIE` that is a coin-flip inside the rounding of a 5-bit weight, and not
something either runtime got wrong; wider than that, it is.

This matters because the file that ships is Q5_1. One of the five prompts
diverges on it at a margin of 0.0023 nats, every run, and the check used to
call that FAILED — a red light on a correct runtime, which is worse than no
light at all.

Exit status is 0 only if every prompt either matched or diverged at a tie, and
the repeat is unchanged.
"""

import argparse
import json
import os
import re
import subprocess
import sys
import time
import urllib.error
import urllib.request

HOME = os.path.expanduser("~")
WORK = os.environ.get("STARX_WORK", os.path.join(HOME, ".cache", "starx"))

DEFAULT_MODEL = os.path.join(WORK, "models", "tiny12.gguf")
# Place Tiny 1.2 here as tiny12.gguf (or pass --model). Export from TinyLM
# ckpt_tiny12 — do not invent weights. Without the file this check cannot run.
DEFAULT_LLAMA = os.path.join(WORK, "llama", "lib", "llama-server")
DEFAULT_OURS = os.path.join(
    os.environ.get("CARGO_TARGET_DIR", os.path.join(WORK, "target")),
    "release", "starx-infer",
)


def model_id(path):
    """Wire name = GGUF filename stem (`tiny12.gguf` -> `tiny12`)."""
    return os.path.splitext(os.path.basename(path))[0]

# Short, and varied in what they exercise: a fact, an instruction, an
# arithmetic step, and one that runs past any natural stopping point. Tiny 1.2
# is a base model and its answers are not expected to be good -- they are
# expected to be *identical*, which is a different property and the only one
# this script has an opinion about.
PROMPTS = [
    "The capital of France is",
    "Write one sentence about the sea.",
    "2 + 2 =",
    "Once upon a time",
    "List three colours:",
]


def wait_for_port(url, deadline, proc, what):
    """Block until the server answers, or say why it never did."""
    while time.time() < deadline:
        if proc.poll() is not None:
            return "%s exited with %s before it listened" % (what, proc.returncode)
        try:
            with urllib.request.urlopen(url, timeout=2) as r:
                if r.status < 500:
                    return None
        except (urllib.error.URLError, OSError):
            time.sleep(0.5)
    return "%s never answered on %s" % (what, url)


def ask(port, prompt, predict, model):
    """One greedy completion, in the shape the desktop sends."""
    body = json.dumps({
        "model": model,
        "messages": [{"role": "user", "content": prompt}],
        "temperature": 0,
        "seed": 0,
        "max_tokens": predict,
        "stream": False,
    }).encode()
    req = urllib.request.Request(
        "http://127.0.0.1:%d/v1/chat/completions" % port,
        data=body, headers={"Content-Type": "application/json"},
    )
    started = time.time()
    with urllib.request.urlopen(req, timeout=300) as r:
        got = json.load(r)
    return got["choices"][0]["message"]["content"], time.time() - started


def start(binary, model, port, extra=()):
    """A server on its own port, with its output kept for the failure case."""
    cmd = [binary, "--model", model, "--host", "127.0.0.1", "--port", str(port),
           "--ctx-size", "2048", "--n-gpu-layers", "0", "--threads", "2",
           "--no-webui", *extra]
    env = dict(os.environ)
    # llama.cpp dlopens its CPU backends from the directory holding the
    # executable, so a split bin/lib layout answers "no backends are loaded".
    env["LD_LIBRARY_PATH"] = os.path.dirname(os.path.realpath(binary)) + ":" + \
        env.get("LD_LIBRARY_PATH", "")
    return subprocess.Popen(cmd, stdout=subprocess.PIPE,
                            stderr=subprocess.STDOUT, env=env)


def first_difference(a, b):
    """Where two answers part company, in words rather than characters.

    Character offsets are a poor way to read this: two answers that differ by
    one token look like they differ from the middle of a word onward. Splitting
    on whitespace puts the divergence where a person would point at it.
    """
    aw, bw = a.split(), b.split()
    for i, (x, y) in enumerate(zip(aw, bw)):
        if x != y:
            return i, " ".join(aw[max(0, i - 4):i + 4]), " ".join(bw[max(0, i - 4):i + 4])
    if len(aw) != len(bw):
        i = min(len(aw), len(bw))
        return i, " ".join(aw[max(0, i - 4):i + 4]), " ".join(bw[max(0, i - 4):i + 4])
    return None, "", ""


# How close two candidates have to be before a disagreement between the two
# runtimes says nothing about either of them.
#
# In nats, on llama.cpp's own logits. A position where its best two tokens are
# this close is a coin-flip: the weights are stored to five bits, and the last
# of those does not survive being multiplied by an activation and summed over a
# few thousand terms. Either runtime can land either side of it while doing the
# same arithmetic correctly.
#
# Chosen from the data rather than from taste. On the shipped Q5_1 file the one
# position where the two runtimes disagree has a margin of 0.0023, and the
# narrowest *decisive* gap in the same answer -- a position where they agree --
# is 0.063. 0.05 sits in that valley.
#
# That was one observation, so it was checked the other way round: against a
# runtime broken on purpose, by adding a constant to every Q5_1 dot product.
# (The first attempt scaled them instead, by 0.05%, and changed nothing at all
# -- RMSNorm renormalises a uniform scale straight back out. A perturbation has
# to survive normalisation to be a test of anything.)
#
#     added      result                       margin
#     0.0005     ok, one tie                  0.0023   -- under the noise
#     0.002      FAILED                       0.0634
#     0.01       FAILED, and the repeat too   0.73, 0.87
#
# So the threshold catches an error four times smaller than the one that makes
# the answers visibly wrong, and does not fire on rounding. Every margin is
# printed whether it passes or not: a change that starts losing positions by a
# tenth of a nat is a real change, and it should be visible here long before
# anybody has to argue about where the line sits.
TIE = 0.05


def ask_probs(port, prompt, predict, model):
    """The same greedy completion, with the alternatives it was chosen over.

    Only ever asked of llama.cpp, and only after the comparison above has
    finished. Both halves of that matter: our runtime does not report logprobs,
    and a diagnostic that ran *during* the comparison would be an extra
    generation on one of the two servers, changing the cache state that the
    repeat-question test exists to measure.
    """
    body = json.dumps({
        "model": model,
        "messages": [{"role": "user", "content": prompt}],
        "temperature": 0,
        "seed": 0,
        "max_tokens": predict,
        "stream": False,
        "logprobs": True,
        "top_logprobs": 5,
    }).encode()
    req = urllib.request.Request(
        "http://127.0.0.1:%d/v1/chat/completions" % port,
        data=body, headers={"Content-Type": "application/json"},
    )
    with urllib.request.urlopen(req, timeout=300) as r:
        got = json.load(r)
    choice = got["choices"][0]
    lp = choice.get("logprobs") or {}
    return choice["message"]["content"], lp.get("content") or []


def divergence_margin(tokens, ours):
    """How much llama.cpp preferred its own token to the one we took.

    Walks its answer a token at a time, accumulating the text, until our answer
    stops continuing the same way. That position is where the two parted, in
    *tokens* -- which is the unit the logits are in, unlike the word offset the
    report shows a person.

    Returns `(index, theirs, ours, margin)` in nats, or a `margin` of None when
    the token we took is not among the alternatives it reported. That is not a
    tie: five candidates covered every position observed so far, and falling
    outside them means the two runtimes were not close.
    """
    acc = ""
    for i, t in enumerate(tokens):
        mine = t["token"]
        if ours.startswith(acc + mine):
            acc += mine
            continue
        rest = ours[len(acc):]
        alts = t.get("top_logprobs") or []
        best = alts[0]["logprob"] if alts else t.get("logprob", 0.0)
        # Longest first: ' in' and ' instruction' can both continue the same
        # text, and the one that matches more of it is the token we took.
        for a in sorted(alts, key=lambda a: -len(a["token"] or "")):
            if a["token"] and rest.startswith(a["token"]):
                return i, mine, a["token"], best - a["logprob"]
        return i, mine, rest[:16], None
    # Their answer is a prefix of ours, or the two are equal. Either way there
    # is no position to read a margin at.
    return None


def classify(prompt, theirs, ours, port, predict):
    """A divergence, read as a coin-flip or as a fault, and said out loud."""
    again, tokens = ask_probs(port, prompt, predict, mid)
    if not tokens:
        print("      (llama.cpp reported no logprobs; cannot tell a tie from a fault)")
        return False
    # Greedy and seeded, so this second ask should have produced the same answer
    # as the one being explained. If it did not, the alternatives below belong
    # to a different generation and the margin read off them means nothing.
    if again.strip() != theirs.strip():
        print("      (llama.cpp did not repeat its own answer; margin not read)")
        return False
    found = divergence_margin(tokens, ours)
    if found is None:
        print("      (the answers share every token llama.cpp reported)")
        return False
    i, mine, took, margin = found
    if margin is None:
        print("      token %d: theirs %s, ours %s — not in its top 5"
              % (i, json.dumps(mine), json.dumps(took)))
        return False
    tie = margin < TIE
    print("      token %d: theirs %s, ours %s — margin %.4f nats%s"
          % (i, json.dumps(mine), json.dumps(took), margin,
             ", a tie" if tie else ""))
    return tie


def main():
    p = argparse.ArgumentParser()
    p.add_argument("--model", default=DEFAULT_MODEL)
    p.add_argument("--llama", default=DEFAULT_LLAMA)
    p.add_argument("--ours", default=DEFAULT_OURS)
    p.add_argument("--prompt", action="append")
    p.add_argument("--predict", type=int, default=32)
    p.add_argument("--start-timeout", type=int, default=240)
    args = p.parse_args()

    for path, what in ((args.model, "model"), (args.llama, "llama-server"),
                       (args.ours, "starx-infer")):
        if not os.path.exists(path):
            print("no %s at %s" % (what, path))
            return 2

    prompts = args.prompt or PROMPTS
    print("model     %s (%.0f MB)"
          % (os.path.basename(args.model), os.path.getsize(args.model) / 1e6))
    print("theirs    %s" % args.llama)
    print("ours      %s" % args.ours)
    print("prompts   %d, %d tokens each, greedy\n" % (len(prompts), args.predict))

    mid = model_id(args.model)
    theirs = start(args.llama, args.model, 8091)
    ours = start(args.ours, args.model, 8092)
    try:
        deadline = time.time() + args.start_timeout
        for proc, port, what in ((theirs, 8091, "llama-server"),
                                 (ours, 8092, "starx-infer")):
            err = wait_for_port("http://127.0.0.1:%d/health" % port,
                                deadline, proc, what)
            if err:
                print(err)
                out = proc.stdout.read(4000).decode("utf-8", "replace") \
                    if proc.stdout else ""
                print(out[-2000:])
                return 1

        same = 0
        t_theirs = t_ours = 0.0
        # Kept, not explained yet. Reading the alternatives behind a divergence
        # means asking llama.cpp another question, and doing that here would
        # put a generation between two of the comparison's own — which is the
        # exact thing the repeat-question test below is trying to detect.
        diverged = []
        for prompt in prompts:
            a, ta = ask(8091, prompt, args.predict, mid)
            b, tb = ask(8092, prompt, args.predict, mid)
            t_theirs += ta
            t_ours += tb
            # Trailing whitespace is not a difference anybody can see, and the
            # two servers disagree about whether to keep it.
            match = a.strip() == b.strip()
            same += match
            print("%-34s %s  (%.1fs / %.1fs)"
                  % (json.dumps(prompt)[:34], "same" if match else "DIFFERENT",
                     ta, tb))
            if not match:
                i, ctx_a, ctx_b = first_difference(a.strip(), b.strip())
                aw, bw = a.split(), b.split()
                n_diff = sum(1 for x, y in zip(aw, bw) if x != y)
                print("      diverges at word %s" % i)
                print("      theirs: ...%s..." % ctx_a)
                print("      ours:   ...%s..." % ctx_b)
                # How much differs, not just where it starts.
                #
                # The context window above shows four words either side, and
                # that is genuinely misleading: a single flipped token looks
                # identical to a wholesale divergence, because in both cases
                # the words just before and after happen to line up. This line
                # is what distinguishes them, and it corrected a wrong reading
                # of exactly that -- "one word, then it re-converges" was
                # thirteen of twenty-four positions differing.
                print("      %d words vs %d, %d positions differ"
                      % (len(aw), len(bw), n_diff))
                diverged.append((prompt, a, b))

        # And the same question twice, with a different one in between.
        #
        # Our runtime keeps its key/value cache between requests and reuses
        # whatever prefix a new prompt shares with the last one, so an answer
        # can now depend on what was asked before it. That is the one way this
        # optimisation can go wrong, and it is invisible to a comparison that
        # asks each question once: a stale entry produces a fluent, plausible,
        # different answer.
        #
        # llama.cpp is asked the same way, so this also stays a comparison
        # rather than becoming a check of our own bookkeeping.
        stable = True
        if len(prompts) >= 2:
            first_again_a, _ = ask(8091, prompts[0], args.predict, mid)
            first_again_b, _ = ask(8092, prompts[0], args.predict, mid)
            again = first_again_b.strip() == first_again_a.strip()
            print("\n%-34s %s"
                  % ("asked again after others", "same" if again else "DIFFERENT"))
            if not again:
                i, ctx_a, ctx_b = first_difference(
                    first_again_a.strip(), first_again_b.strip()
                )
                print("      diverges at word %s" % i)
                print("      theirs: ...%s..." % ctx_a)
                print("      ours:   ...%s..." % ctx_b)
            stable = again

        print("\n%d/%d identical" % (same, len(prompts)))

        # Why a divergence is not on its own a fault, and how this decides.
        #
        # Decoding is greedy, so one flipped token changes the context for
        # every token after it: a coin-flip between two nearly-equal logits and
        # a genuinely wrong forward pass both end in answers that differ nearly
        # everywhere. The answers cannot tell those apart, and this script used
        # to say so and stop -- printing FAILED and asking whoever ran it to
        # re-run against `tiny11-Q8_0.gguf` and reason about the result.
        #
        # That was a check that cried wolf on the file that actually ships.
        # tiny11.gguf is Q5_1 and one of the five prompts diverges on it every
        # time, so RESULT was FAILED on a correct runtime -- which is worse
        # than not checking, because the next real fault arrives looking
        # exactly like the failure everybody has learned to wave through.
        #
        # The logits decide it instead. llama.cpp will report what it was
        # choosing between at each position, so the question "was this close?"
        # has an answer in nats rather than an opinion. A margin under `TIE` is
        # a coin-flip and not a disagreement about arithmetic; anything wider
        # is, and still fails.
        ties = 0
        for prompt, a, b in diverged:
            print("\n%-34s explaining the divergence" % json.dumps(prompt)[:34])
            if classify(prompt, a, b, 8091, args.predict):
                ties += 1

        # Every prompt landing on a tie would be its own kind of suspicious --
        # ties are rare, and a runtime that only ever meets them is more likely
        # to be wrong in a way that shifts every logit slightly. Said rather
        # than enforced: on five prompts the threshold for "all of them" is too
        # easily reached to hang an exit status on.
        if ties and ties == len(prompts):
            print("\n      every prompt diverged, each at a tie — worth a look")

        ok = (same + ties == len(prompts)) and stable
        print("\ntime      theirs %.1fs, ours %.1fs (%.2fx)"
              % (t_theirs, t_ours, t_ours / t_theirs if t_theirs else 0))
        if ties:
            print("RESULT: %s (%d identical, %d at a tie)"
                  % ("ok" if ok else "FAILED", same, ties))
        else:
            print("RESULT: %s" % ("ok" if ok else "FAILED"))
        return 0 if ok else 1
    finally:
        for proc in (theirs, ours):
            proc.kill()
            proc.wait()


if __name__ == "__main__":
    sys.exit(main())
