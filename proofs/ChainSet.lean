import Std

namespace ChainSet

-- The table stores sets of chains in the order they were first used.
abbrev Chains := List Nat

structure Table where
  entries : Array Chains
  index : Std.ExtHashMap Chains Nat

def Valid (t : Table) :=
  ∀ (i : Nat) (c : Chains), t.entries[i]? = some c → t.index[c]? = some i

def reference (t : Table) (c : Chains) : Table × Nat :=
  match t.index[c]? with
  | some i => (t, i)
  | none => (⟨t.entries.push c, t.index.insert c t.entries.size⟩, t.entries.size)

def fast (t : Table) (hint : Option Nat) (c : Chains) : Table × Nat :=
  match hint with
  | some i => if t.entries[i]? == some c then (t, i) else reference t c
  | none => reference t c

theorem fast_eq_reference (t : Table) (h : Valid t) (hint : Option Nat) (c : Chains) :
    fast t hint c = reference t c := by
  cases hint with
  | none => rfl
  | some i =>
    by_cases hit : t.entries[i]? = some c
    · simp [fast, hit, reference, h i c hit]
    · simp [fast, hit]

theorem valid (t : Table) (h : Valid t) (c : Chains) : Valid (reference t c).1 := by
  unfold reference
  cases get : t.index[c]? with
  | some _ => exact h
  | none =>
    intro i d lookup
    simp only [Array.getElem?_push] at lookup
    simp only [Std.ExtHashMap.getElem?_insert, beq_iff_eq]
    split at lookup
    · rename_i eq
      have same := Option.some.inj lookup
      subst d
      simp [eq]
    · have old := h i d lookup
      have ne : c ≠ d := by
        intro same
        subst d
        simp [get] at old
      simp [ne, old]

abbrev Intern := Table → Option Nat → Chains → Table × Nat

def process (intern : Intern) (t : Table) (out : Array Nat) :
    List (Option Nat × Chains) → Table × Array Nat
  | [] => (t, out)
  | (hint, chains) :: rest =>
    let (next, i) := intern t hint chains
    process intern next (out.push i) rest

-- The previous clock can be unobserved, shared or a miss.
theorem process_eq (rows : List (Option Nat × Chains)) (t : Table) (h : Valid t)
    (out : Array Nat) :
    process fast t out rows = process (fun s _ => reference s) t out rows := by
  induction rows generalizing t out with
  | nil => rfl
  | cons row rest ih =>
    obtain ⟨hint,c⟩ := row
    simp only [process, fast_eq_reference t h]
    exact ih _ (valid t h c) _

end ChainSet
