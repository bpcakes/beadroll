import Std

namespace Segment

namespace Lines

abbrev Byte := Fin 256

def prepend (b : Byte) : List (List Byte) → List (List Byte)
  | [] => [[b]]
  | line :: rest => (b :: line) :: rest

def reference : List Byte → List (List Byte)
  | [] => [[]]
  | b :: bs => if b = 10 then [] :: reference bs else prepend b (reference bs)

-- Newline positions in order, followed by the length even for a trailing newline.
def ends : List Byte → List Nat
  | [] => [0]
  | b :: bs =>
    let later := (ends bs).map Nat.succ
    if b = 10 then 0 :: later else later

theorem ends_nonempty (bs : List Byte) : ends bs ≠ [] := by
  induction bs with
  | nil => simp [ends]
  | cons b bs ih =>
    simp only [ends]
    split <;> simp [ih]

def slices (data : List Byte) (start : Nat) : List Nat → List (List Byte)
  | [] => []
  | stop :: rest =>
    ((data.drop start).take (stop - start)) :: slices data (stop + 1) rest

theorem shift (b : Byte) (bs : List Byte) (start : Nat) (is : List Nat) :
    slices (b :: bs) (start + 1) (is.map Nat.succ) = slices bs start is := by
  induction is generalizing start with
  | nil => rfl
  | cons i is ih => simp [slices, ih]

theorem extend (b : Byte) (bs : List Byte) (is : List Nat) (h : is ≠ []) :
    slices (b :: bs) 0 (is.map Nat.succ) = prepend b (slices bs 0 is) := by
  cases is with
  | nil => contradiction
  | cons i is => simp [slices, shift, prepend]

theorem fast_eq_reference (bs : List Byte) : slices bs 0 (ends bs) = reference bs := by
  induction bs with
  | nil => rfl
  | cons b bs ih =>
    by_cases h : b = 10
    · simp [ends, h, reference, slices, shift, ih]
    · simp [ends, h, reference, extend b bs _ (ends_nonempty bs), ih]

end Lines

-- The same line decoder classifies each physical line, including an empty one
-- after a trailing newline. A syntax error includes its original line number.
inductive Line (α ε : Type) where
  | blank
  | bad (error : ε)
  | parsed (record : α)

structure Result (σ ε : Type) where
  state : σ
  errors : List ε

variable {α σ ε : Type}

def decode : List (Line α ε) → List ε × List α
  | [] => ([], [])
  | l :: ls =>
    let (errors, records) := decode ls
    match l with
    | .blank => (errors, records)
    | .bad e => (if ls.length = 0 then errors else e :: errors, records)
    | .parsed x => (errors, x :: records)

variable (step : σ → α → Result σ ε)

def admit (s : σ) : List α → Result σ ε
  | [] => ⟨s, []⟩
  | x :: xs =>
    let now := step s x
    let later := admit now.state xs
    ⟨later.state, now.errors ++ later.errors⟩

def reference (s : σ) (prior : List ε) (ls : List (Line α ε)) :=
  let (errors, records) := decode ls
  let final := admit step s records
  Result.mk final.state (prior ++ errors ++ final.errors)

-- Admit each record immediately. Insert syntax errors before this segment's
-- admission errors at the end, preserving the prefix from earlier segments.
def stream (s : σ) (syntaxErrors admissionErrors : Array ε) :
    List (Line α ε) → Result σ ε
  | [] => ⟨s, syntaxErrors.toList ++ admissionErrors.toList⟩
  | .blank :: ls => stream s syntaxErrors admissionErrors ls
  | .bad e :: ls =>
    let errors := if ls.isEmpty then syntaxErrors else syntaxErrors.push e
    stream s errors admissionErrors ls
  | .parsed x :: ls =>
    let now := step s x
    stream now.state syntaxErrors (admissionErrors ++ now.errors.toArray) ls

theorem stream_eq (ls : List (Line α ε)) (s : σ) (syntaxErrors admissionErrors : Array ε) :
    stream step s syntaxErrors admissionErrors ls =
      let (errors, records) := decode ls
      let final := admit step s records
      Result.mk final.state (syntaxErrors.toList ++ errors ++ admissionErrors.toList ++ final.errors) := by
  induction ls generalizing s syntaxErrors admissionErrors with
  | nil => simp [stream, decode, admit]
  | cons l ls ih =>
    cases l with
    | blank => simp [stream, ih, decode]
    | bad e =>
      by_cases last : ls = [] <;>
        simp [stream, last, ih, decode, admit, List.append_assoc]
    | parsed x => simp [stream, ih, decode, admit, List.append_assoc]

def fast (s : σ) (prior : List ε) (ls : List (Line α ε)) :=
  let final := stream step s #[] #[] ls
  Result.mk final.state (prior ++ final.errors)

theorem fast_eq_reference (s : σ) (prior : List ε) (ls : List (Line α ε)) :
    fast step s prior ls = reference step s prior ls := by
  simp [fast, reference, stream_eq, List.append_assoc]

theorem read_eq_reference (s : σ) (prior : List ε) (bytes : List Lines.Byte)
    (classify : Nat → List Lines.Byte → Line α ε) :
    fast step s prior ((Lines.slices bytes 0 (Lines.ends bytes)).mapIdx classify) =
      reference step s prior ((Lines.reference bytes).mapIdx classify) := by
  rw [Lines.fast_eq_reference, fast_eq_reference]

end Segment
