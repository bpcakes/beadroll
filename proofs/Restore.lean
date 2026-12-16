import Std

namespace Restore

-- Successful decoding yields distinct issues in insertion order. The validation
-- step includes the duplicate-ID check and any failure reading the trailer.
structure Snapshot (Row Waiting Children : Type) where
  rows : Array Row
  waiting : Waiting
  children : Children

variable {Row Waiting Children Err : Type}
variable (wait : Waiting → Row → Waiting) (child : Children → Row → Children)
variable (initial : Waiting) (empty : Children)
variable (validate : Array Row → Except Err Unit)

def index (rows : Array Row) : Snapshot Row Waiting Children :=
  ⟨rows, rows.foldl wait initial, rows.foldl child empty⟩

def insert (s : Snapshot Row Waiting Children) (x : Row) : Snapshot Row Waiting Children :=
  ⟨s.rows.push x, wait s.waiting x, child s.children x⟩

theorem distribute (rows : Array Row) (x : Row) :
    insert wait child (index wait child initial empty rows) x =
      index wait child initial empty (rows.push x) := by
  simp [index, insert]

def decode (rows : Array Row) : List (Except Err Row) → Except Err (Array Row)
  | [] => .ok rows
  | .error e :: _ => .error e
  | .ok x :: rest => decode (rows.push x) rest

def reference (rows : Array Row) (xs : List (Except Err Row)) :
    Except Err (Snapshot Row Waiting Children) := do
  let all ← decode rows xs
  validate all
  return index wait child initial empty all

def stream (s : Snapshot Row Waiting Children) :
    List (Except Err Row) → Except Err (Snapshot Row Waiting Children)
  | [] => do
    validate s.rows
    return s
  | .error e :: _ => .error e
  | .ok x :: rest => stream (insert wait child s x) rest

theorem stream_eq (rows : Array Row) (xs : List (Except Err Row)) :
    stream wait child validate (index wait child initial empty rows) xs =
      reference wait child initial empty validate rows xs := by
  induction xs generalizing rows with
  | nil => rfl
  | cons entry rest ih =>
    cases entry with
    | error e => rfl
    | ok x =>
      rw [stream, distribute, ih]
      rfl

def fast (xs : List (Except Err Row)) :=
  stream wait child validate ⟨#[], initial, empty⟩ xs

theorem fast_eq_reference (xs : List (Except Err Row)) :
    fast wait child initial empty validate xs =
      reference wait child initial empty validate #[] xs := by
  simpa [fast, index] using stream_eq wait child initial empty validate #[] xs

end Restore
