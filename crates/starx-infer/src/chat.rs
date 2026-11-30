//! Turning a conversation into a prompt, choosing the next token, and knowing
//! when to stop.

use crate::json::Json;

/// Render the messages the way the model's own chat template does.
///
/// The template travels in the file, as `tokenizer.chat_template`, and it is
/// this shape:
///
///     ### System:
///     {content}
///     ### Instruction:
///     {content}
///     ### Response:
///     {content}
///
/// with a bare `### Response:` at the end to hand over. It is reproduced here
/// rather than interpreted: the template is Jinja, and shipping a Jinja engine
/// to expand six lines of it would be a large dependency for a fixed string.
/// The pairing is asserted in the tests against the template the file carries,
/// so a model whose template changes fails a test rather than quietly getting
/// a prompt it was not trained on.
pub fn prompt(messages: &[Json]) -> String {
    let mut out = String::new();
    for m in messages {
        let role = m.get("role").and_then(|v| v.as_str()).unwrap_or("user");
        let content = m.get("content").and_then(|v| v.as_str()).unwrap_or("");
        let head = match role {
            "system" => "### System:\n",
            "assistant" => "### Response:\n",
            // Anything unrecognised is treated as something the user said.
            // Dropping it would silently lose a turn, and a lost turn reads as
            // the model ignoring the question.
            _ => "### Instruction:\n",
        };
        out.push_str(head);
        out.push_str(content);
        out.push('\n');
    }
    out.push_str("### Response:\n");
    out
}

/// Holds back text that might turn out to be the start of a stop sequence.
///
/// Without this the panel shows `### Instruction:` for an instant before the
/// generation is cut — the stop string is only recognisable once it is
/// complete, and by then it has already been streamed. So any tail of the
/// pending text that is a prefix of a stop sequence is held until the next
/// token says whether it was one.
pub struct Stop {
    needles: Vec<String>,
    pending: String,
}

impl Stop {
    pub fn new(needles: Vec<String>) -> Stop {
        // Empty needles would match at every position and stop generation
        // immediately; the panel would show nothing and look broken.
        Stop {
            needles: needles.into_iter().filter(|n| !n.is_empty()).collect(),
            pending: String::new(),
        }
    }

    /// Add generated text. Returns what is safe to show, and whether a stop
    /// sequence was reached.
    pub fn push(&mut self, text: &str) -> (String, bool) {
        self.pending.push_str(text);

        if let Some(at) = self
            .needles
            .iter()
            .filter_map(|n| self.pending.find(n.as_str()))
            .min()
        {
            let emit = self.pending[..at].to_string();
            self.pending.clear();
            return (emit, true);
        }

        // The longest tail that could still become a stop sequence.
        let b = self.pending.as_bytes();
        let mut hold = 0;
        for n in &self.needles {
            let nb = n.as_bytes();
            let max = (nb.len() - 1).min(b.len());
            for k in (1..=max).rev() {
                if b[b.len() - k..] == nb[..k] {
                    hold = hold.max(k);
                    break;
                }
            }
        }

        let mut cut = b.len() - hold;
        // A held tail must not split a character in half.
        while cut > 0 && !self.pending.is_char_boundary(cut) {
            cut -= 1;
        }
        let emit = self.pending[..cut].to_string();
        self.pending.drain(..cut);
        (emit, false)
    }

    /// Whatever is still held when generation ends for another reason.
    pub fn flush(&mut self) -> String {
        std::mem::take(&mut self.pending)
    }
}

/// How the next token is chosen.
///
/// The panel sends no sampling settings — only a stop list — so these are the
/// defaults it gets. They are aimed at a small base model: a base model has
/// never been taught that a reply ends, and left at temperature 1 with no
/// repetition penalty it will happily write the same clause four times.
pub struct Sampler {
    pub temperature: f32,
    pub top_p: f32,
    pub top_k: usize,
    pub repeat_penalty: f32,
    /// How far back the repetition penalty looks.
    pub repeat_window: usize,
    rng: u64,
}

impl Sampler {
    pub fn new(seed: u64) -> Sampler {
        Sampler {
            temperature: 0.7,
            top_p: 0.9,
            top_k: 40,
            repeat_penalty: 1.1,
            repeat_window: 64,
            // Zero is a fixed point of xorshift — it would return zero
            // forever, which here means the same token forever.
            rng: if seed == 0 { 0x9e3779b97f4a7c15 } else { seed },
        }
    }

    fn next_f32(&mut self) -> f32 {
        // xorshift64*, which is small, fast and good enough to pick between
        // forty candidates. Nothing here is cryptographic.
        let mut x = self.rng;
        x ^= x >> 12;
        x ^= x << 25;
        x ^= x >> 27;
        self.rng = x;
        let v = x.wrapping_mul(0x2545F4914F6CDD1D);
        // Top 24 bits into [0, 1).
        (v >> 40) as f32 / (1u32 << 24) as f32
    }

    /// Choose a token. `recent` is the tail of what has already been produced.
    pub fn pick(&mut self, logits: &mut [f32], recent: &[u32]) -> u32 {
        // Greedy means greedy.
        //
        // Temperature 0 is a request for the model's own most likely token,
        // and it is what anybody comparing two runtimes, or reproducing a
        // result, will ask for. The repetition penalty used to be applied
        // above this line, so it reshaped the logits first and the argmax was
        // taken over the reshaped ones -- decoding that is deterministic,
        // looks greedy, and is not.
        //
        // It cost a wrong answer about this runtime. `scripts/infer-check.py`
        // put it beside llama.cpp on the same weights at temperature 0 and got
        // 1 prompt in 5 matching. The first generated token always agreed --
        // the winner is rarely a token already in the prompt -- and everything
        // after it drifted, because llama.cpp was free to repeat and this was
        // being pushed away from repeating. On `2 + 2 =` llama.cpp answered
        // `100000000000000` and this answered `100;` and then some C.
        //
        // The penalty stays for sampled decoding, where it earns its place:
        // Tiny 1.1 is a base model and it loops.
        if self.temperature > 0.0 && self.repeat_penalty != 1.0 {
            let from = recent.len().saturating_sub(self.repeat_window);
            for &id in &recent[from..] {
                if let Some(l) = logits.get_mut(id as usize) {
                    // Dividing a negative logit would make it *more* likely,
                    // so the sign decides which way the penalty applies.
                    *l = if *l > 0.0 {
                        *l / self.repeat_penalty
                    } else {
                        *l * self.repeat_penalty
                    };
                }
            }
        }

        if self.temperature <= 0.0 {
            let mut best = 0usize;
            for i in 1..logits.len() {
                if logits[i] > logits[best] {
                    best = i;
                }
            }
            return best as u32;
        }

        let k = self.top_k.clamp(1, logits.len());
        let mut cand: Vec<(f32, u32)> = logits
            .iter()
            .enumerate()
            .map(|(i, &l)| (l, i as u32))
            .collect();

        // Partition rather than sort: the vocabulary is 33039 wide and only
        // the best forty of them can be chosen.
        if k < cand.len() {
            cand.select_nth_unstable_by(k - 1, |a, b| b.0.total_cmp(&a.0));
            cand.truncate(k);
        }
        cand.sort_unstable_by(|a, b| b.0.total_cmp(&a.0));

        let max = cand[0].0;
        let mut sum = 0.0f32;
        for c in cand.iter_mut() {
            c.0 = ((c.0 - max) / self.temperature).exp();
            sum += c.0;
        }

        // Nucleus: keep the shortest run of candidates whose probability adds
        // up to top_p. The first is always kept, so this cannot empty the set.
        let mut cum = 0.0f32;
        let mut keep = cand.len();
        for (i, c) in cand.iter().enumerate() {
            cum += c.0 / sum;
            if cum >= self.top_p {
                keep = i + 1;
                break;
            }
        }
        cand.truncate(keep);

        let total: f32 = cand.iter().map(|c| c.0).sum();
        let mut r = self.next_f32() * total;
        for c in &cand {
            r -= c.0;
            if r <= 0.0 {
                return c.1;
            }
        }
        // Only reachable through floating-point drift at the very end.
        cand.last().unwrap().1
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::json::parse;

    #[test]
    fn prompt_matches_the_template_shape() {
        let j = parse(
            br#"[{"role":"system","content":"be brief"},
                 {"role":"user","content":"hi"},
                 {"role":"assistant","content":"hello"},
                 {"role":"user","content":"more"}]"#,
        )
        .unwrap();
        let p = prompt(j.as_arr().unwrap());
        assert_eq!(
            p,
            "### System:\nbe brief\n\
             ### Instruction:\nhi\n\
             ### Response:\nhello\n\
             ### Instruction:\nmore\n\
             ### Response:\n"
        );
    }

    #[test]
    fn an_unknown_role_is_kept_as_an_instruction() {
        let j = parse(br#"[{"role":"tool","content":"x"}]"#).unwrap();
        assert!(prompt(j.as_arr().unwrap()).contains("### Instruction:\nx\n"));
    }

    /// The whole point of the hold: a partial stop sequence must not reach the
    /// panel, and must be released if it turns out to be ordinary text.
    #[test]
    fn a_partial_stop_sequence_is_held_then_released() {
        let mut s = Stop::new(vec!["\n### ".into()]);
        assert_eq!(s.push("hello"), ("hello".into(), false));
        // "\n##" could be the start of the needle, so none of it goes out.
        assert_eq!(s.push("\n##"), (String::new(), false));
        // It was not: the held text is released with what followed.
        assert_eq!(s.push("hash"), ("\n##hash".into(), false));
    }

    #[test]
    fn a_complete_stop_sequence_cuts_the_text() {
        let mut s = Stop::new(vec!["\n### ".into(), "### Instruction:".into()]);
        let (emit, stopped) = s.push("an answer.\n### Instruction: next");
        assert_eq!(emit, "an answer.");
        assert!(stopped);
    }

    #[test]
    fn the_earliest_stop_sequence_wins() {
        let mut s = Stop::new(vec!["ZZ".into(), "AA".into()]);
        let (emit, stopped) = s.push("one AA two ZZ");
        assert_eq!(emit, "one ");
        assert!(stopped);
    }

    /// A held tail is bytes, and the text is UTF-8. Cutting between the two
    /// bytes of "é" would panic on a string slice.
    #[test]
    fn holding_never_splits_a_character() {
        let mut s = Stop::new(vec!["\u{e9}X".into()]);
        let (emit, _) = s.push("caf\u{e9}");
        assert!(emit.is_empty() || emit.is_char_boundary(emit.len()));
        let (rest, _) = s.push("!");
        assert_eq!(format!("{emit}{rest}"), "caf\u{e9}!");
    }

    #[test]
    fn an_empty_needle_does_not_stop_everything() {
        let mut s = Stop::new(vec![String::new(), "Q".into()]);
        assert_eq!(s.push("text"), ("text".into(), false));
    }

    #[test]
    fn greedy_sampling_takes_the_largest_logit() {
        let mut s = Sampler::new(1);
        s.temperature = 0.0;
        s.repeat_penalty = 1.0;
        let mut l = vec![0.1, 5.0, -3.0, 4.9];
        assert_eq!(s.pick(&mut l, &[]), 1);
    }

    #[test]
    fn the_repetition_penalty_pushes_both_signs_down() {
        let mut s = Sampler::new(1);
        // A real temperature, because the penalty is part of sampling and no
        // longer runs without one. `top_k = 1` is what keeps the choice
        // deterministic here -- this used to lean on `temperature = 0` for
        // that, which is exactly the conflation the sampler had.
        s.temperature = 0.5;
        s.top_k = 1;
        s.repeat_penalty = 2.0;
        // Token 1 wins on its own, but it has just been used.
        let mut l = vec![3.0, 4.0, -1.0];
        assert_eq!(s.pick(&mut l, &[1]), 0);
        // A negative logit must be made smaller, not larger.
        let mut l = vec![-1.0, -4.0];
        s.pick(&mut l, &[0]);
        assert_eq!(l[0], -2.0);
    }

    /// Temperature 0 is a request for the model's own argmax, and nothing may
    /// quietly reshape the distribution first.
    ///
    /// This is the bug `scripts/infer-check.py` found: the penalty ran before
    /// the greedy branch, so "greedy" decoding was argmax over penalised
    /// logits. It matched llama.cpp on 1 prompt in 5 and looked deterministic
    /// the whole time, which is why no unit test had caught it.
    #[test]
    fn greedy_is_not_touched_by_the_repetition_penalty() {
        let mut s = Sampler::new(1);
        s.temperature = 0.0;
        s.repeat_penalty = 2.0;
        // Token 1 is the largest and has just been used. Greedy must still
        // return it, and must not have altered the logits to decide that.
        let mut l = vec![3.0, 4.0, -1.0];
        assert_eq!(s.pick(&mut l, &[1, 1, 1]), 1);
        assert_eq!(l, vec![3.0, 4.0, -1.0], "greedy must not rewrite logits");
    }

    /// Sampling must only ever return a real token id, whatever the settings.
    #[test]
    fn sampling_stays_in_range() {
        let mut s = Sampler::new(7);
        for temp in [0.0, 0.1, 1.0, 5.0] {
            for top_p in [0.01, 0.5, 1.0] {
                s.temperature = temp;
                s.top_p = top_p;
                for _ in 0..200 {
                    let mut l: Vec<f32> = (0..50).map(|i| (i as f32 * 0.31).sin() * 4.0).collect();
                    let id = s.pick(&mut l, &[3, 4, 5]);
                    assert!((id as usize) < 50, "{id} out of range at {temp}/{top_p}");
                }
            }
        }
    }
}
