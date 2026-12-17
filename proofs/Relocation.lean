import Std

namespace Relocation

-- Each observed clock is an offset and a chain-set index. Copying one
-- updates the output arena and returns its new location.
abbrev Clock := Nat × Nat
abbrev Rows := Array (Option Clock)
abbrev Moved := Std.ExtHashMap Clock Clock

variable {α : Type} (copy : α → Clock → α × Clock)

def relocate (memo : Moved) (arena : α) (rows : Rows) :
    List (Option Clock) → α × Rows
  | [] => (arena, rows)
  | none :: rest => relocate memo arena (rows.push none) rest
  | some c :: rest =>
    match memo[c]? with
    | some atNew => relocate memo arena (rows.push (some atNew)) rest
    | none =>
      let (next, atNew) := copy arena c
      relocate (memo.insert c atNew) next (rows.push (some atNew)) rest

def reference (arena : α) (clocks : List (Option Clock)) :=
  relocate copy ∅ arena #[] clocks

def direct (arena : α) (rows : Rows) : List (Option Clock) → α × Rows
  | [] => (arena, rows)
  | none :: rest => direct arena (rows.push none) rest
  | some c :: rest =>
    let (next, atNew) := copy arena c
    direct next (rows.push (some atNew)) rest

abbrev Words := Array (BitVec 64)

def bit (offset : Nat) := (1#64) <<< (offset % 64)

def marked (words : Words) (offset : Nat) :=
  words[offset / 64]?.any fun word => word.getLsbD (offset % 64)

def mark (words : Words) (offset : Nat) : Option Words := do
  let word ← words[offset / 64]?
  if word &&& bit offset = 0#64 then
    return words.setIfInBounds (offset / 64) (word ||| bit offset)
  else none

def check (words : Words) : List (Option Clock) → Bool
  | [] => true
  | none :: rest => check words rest
  | some c :: rest =>
    match mark words c.1 with
    | none => false
    | some next => check next rest

theorem bit_set (i : Nat) : (bit i).getLsbD (i % 64) = true := by
  simp [bit, Nat.mod_lt _ (by decide : 0 < 64)]

theorem update {words next : Words} {i : Nat} (ok : mark words i = some next) :
    marked words i = false ∧ marked next i = true ∧
    ∀ j, marked words j = true → marked next j = true := by
  cases h : words[i / 64]? with
  | none => simp [mark, h] at ok
  | some word =>
    have inside := (Array.getElem?_eq_some_iff.mp h).choose
    by_cases zero : word &&& bit i = 0#64
    · simp [mark, h, zero] at ok
      subst next
      have clear := congrArg (fun w : BitVec 64 => w.getLsbD (i % 64)) zero
      simp [bit_set] at clear
      refine ⟨by simp [marked, h, clear], by simp [marked, inside, bit_set], ?_⟩
      intro j prior
      by_cases same : i / 64 = j / 64
      · simp [marked, ← same, h] at prior
        simp [marked, ← same, inside, prior]
      · simp [marked, same] at prior ⊢
        exact prior
    · simp [mark, h, zero] at ok

def covered (words : Words) (memo : Moved) :=
  ∀ c v : Clock, memo[c]? = some v → marked words c.1 = true

theorem fresh {words next : Words} {memo : Moved} {c : Clock}
    (inv : covered words memo) (ok : mark words c.1 = some next) :
    memo[c]? = none ∧ ∀ v, covered next (memo.insert c v) := by
  obtain ⟨clear, set, preserve⟩ := update ok
  constructor
  · cases h : memo[c]? with
    | none => rfl
    | some v => simp [inv c v h] at clear
  · intro v k x get
    by_cases eq : c = k
    · subst k
      exact set
    · rw [Std.ExtHashMap.getElem?_insert, ite_eq_right (by simpa using eq)] at get
      exact preserve _ (inv k x get)

theorem direct_eq (clocks : List (Option Clock)) (arena : α) (rows : Rows)
    (words : Words) (memo : Moved) (inv : covered words memo)
    (ok : check words clocks = true) :
    direct copy arena rows clocks = relocate copy memo arena rows clocks := by
  induction clocks generalizing arena rows words memo with
  | nil => rfl
  | cons c rest ih =>
    cases c with
    | none => exact ih _ _ _ _ inv ok
    | some c =>
      cases h : mark words c.1 with
      | none => simp [check, h] at ok
      | some next =>
        have step := fresh (c := c) inv h
        simp only [check, h] at ok
        simp only [direct, relocate, step.1]
        exact ih _ _ _ _ (step.2 _) ok

def fast (arena : α) (positions : Nat) (clocks : List (Option Clock)) :=
  let size := (positions + 63) / 64
  if decide (size ≤ clocks.length) && check (Array.replicate size 0) clocks then
    direct copy arena #[] clocks
  else reference copy arena clocks

theorem fast_eq_reference (arena : α) (positions : Nat) (clocks : List (Option Clock)) :
    fast copy arena positions clocks = reference copy arena clocks := by
  simp only [fast]
  split
  · rename_i h
    exact direct_eq copy clocks arena #[] _ ∅ (by simp [covered]) (Bool.and_eq_true_iff.mp h).2
  · rfl

end Relocation
