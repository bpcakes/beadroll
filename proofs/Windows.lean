import Std

namespace Windows

-- A read supplies the path, bytes and metadata, or the first I/O error.
-- Parsing depends only on the file. Installing records, reporting problems
-- and keeping metadata all operate on the running state.
variable {File Data State Error : Type}
variable (decode : File → Data)
variable (install : State → File → Data → State)

structure Readout (State Error : Type) where
  state : State
  error : Option Error

def reference (s : State) : List (Except Error File) → Readout State Error
  | [] => ⟨s, none⟩
  | .error e :: _ => ⟨s, some e⟩
  | .ok f :: rest => reference (install s f (decode f)) rest

-- Only a successful prefix of a window is available to the decoder.
def window : List (Except Error File) → List File × Option Error
  | [] => ([], none)
  | .error e :: _ => ([], some e)
  | .ok f :: rest =>
    let (fs, e) := window rest
    (f :: fs, e)

def step (s : State) (f : File) := install s f (decode f)

theorem split (s : State) (xs : List (Except Error File)) :
    reference decode install s xs =
      let (files, e) := window xs
      ⟨files.foldl (step decode install) s, e⟩ := by
  induction xs generalizing s with
  | nil => rfl
  | cons x xs ih =>
    cases x with
    | error => rfl
    | ok f => simp [reference, window, ih, step]

-- Each job has a fixed input slot. Completion order is irrelevant.
-- A declined job or a failed worker leaves decoding to the caller.
structure Job (File Data : Type) where
  file : File
  cached : Task (Option Data)

variable (prepare : File → Option Data)
variable (sound : ∀ f data, prepare f = some data → data = decode f)

def start (f : File) : Job File Data :=
  ⟨f, Task.spawn fun _ => prepare f⟩

theorem completedJob (f : File) : (start prepare f).cached.get = prepare f := rfl

def join (s : State) (j : Job File Data) :=
  match j.cached.get with
  | some value => install s j.file value
  | none => step decode install s j.file

include sound in
theorem single (s : State) (f : File) :
    join decode install s (start prepare f) = step decode install s f := by
  unfold join
  rw [completedJob]
  cases h : prepare f with
  | none => rfl
  | some d => rw [sound f d h]; rfl

include sound in
theorem ordered (s : State) (files : List File) :
    (files.map (start prepare)).foldl (join decode install) s =
      files.foldl (step decode install) s := by
  induction files generalizing s with
  | nil => rfl
  | cons f fs ih => rw [List.map_cons, List.foldl_cons, single decode install prepare sound, ih, List.foldl_cons]

def batch (s : State) (xs : List (Except Error File)) : Readout State Error :=
  let (files, e) := window xs
  let jobs := files.map (start prepare)
  ⟨jobs.foldl (join decode install) s, e⟩

include sound in
theorem batch_eq (s : State) (xs : List (Except Error File)) :
    batch decode install prepare s xs = reference decode install s xs := by
  rw [split]
  simp [batch, ordered decode install prepare sound]

theorem append (s : State) (xs ys : List (Except Error File)) :
    reference decode install s (xs ++ ys) =
      let r := reference decode install s xs
      if r.error.isSome then r else reference decode install r.state ys := by
  induction xs generalizing s with
  | nil => rfl
  | cons x xs ih =>
    cases x with
    | error => rfl
    | ok f => exact ih _

def fast (s : State) : List (List (Except Error File)) → Readout State Error
  | [] => ⟨s, none⟩
  | group :: rest =>
    let r := batch decode install prepare s group
    if r.error.isSome then r else fast r.state rest

include sound in
theorem fast_eq_reference (s : State) (groups : List (List (Except Error File))) :
    fast decode install prepare s groups = reference decode install s groups.flatten := by
  induction groups generalizing s with
  | nil => rfl
  | cons group rest ih =>
    rw [fast, batch_eq decode install prepare sound, List.flatten_cons, append]
    simp only [ih]

namespace Queue

-- Each submitted job has a fixed worker. Its channel is the subsequence
-- of pending files assigned to that worker, including declined jobs.
variable {Job : Type} (slot : Job → Nat)

def contents (files : List Job) (i : Nat) := files.filter (fun f => slot f == i)

theorem enqueue (files : List Job) (f : Job) (i : Nat) :
    contents slot (files ++ [f]) i =
      if i = slot f then contents slot files i ++ [f] else contents slot files i := by
  by_cases same : i = slot f
  · simp [contents, same]
  · simp [contents, same, Ne.symm same]

theorem first (f : Job) (files : List Job) :
    contents slot (f :: files) (slot f) = f :: contents slot files (slot f) := by
  simp [contents]

theorem pop (f : Job) (files : List Job) (i : Nat) :
    (if i = slot f then (contents slot (f :: files) i).tail
     else contents slot (f :: files) i) = contents slot files i := by
  by_cases same : i = slot f
  · simp [same, first]
  · simp [contents, same, Ne.symm same]

end Queue

namespace Segment

-- A successful parse preserves every nonblank line in input order.
variable {Line Record Problem : Type} (read : Line → Except Problem Record)

def parse : List Line → Option (List (Line × Record))
  | [] => some []
  | line :: rest => do
    let row ← (read line).toOption
    return (line, row) :: (← parse rest)

def expose (r : Line × Record) : Line × Except Problem Record := (r.1, .ok r.2)

def outcomes (xs : List Line) := xs.map fun line => (line, read line)

theorem parse_eq (xs : List Line) (rows : List (Line × Record)) (h : parse read xs = some rows) :
    rows.map (expose (Problem := Problem)) = outcomes read xs := by
  induction xs generalizing rows with
  | nil => simp [parse] at h; simp [← h, outcomes]
  | cons x xs ih =>
    cases hx : read x <;> cases ht : parse read xs <;>
      simp [parse, hx, ht, Except.toOption] at h
    subst rows
    rw [List.map_cons, ih _ ht]
    simp [expose, outcomes, hx]

variable (lines : File → List Line) (completed : File → Bool)

def attempt (f : File) : Option (List (Line × Except Problem Record)) :=
  if completed f then (parse read (lines f)).map (List.map expose) else none

theorem valid (f : File) (data : List (Line × Except Problem Record))
    (ok : attempt read lines completed f = some data) :
    data = outcomes read (lines f) := by
  unfold attempt at ok
  split at ok
  · obtain ⟨rows, done, rfl⟩ := Option.map_eq_some_iff.mp ok
    exact parse_eq read _ _ done
  · contradiction

theorem segments_eq_reference
    (admit : State → File → List (Line × Except Problem Record) → State)
    (s : State) (groups : List (List (Except Error File))) :
    fast (outcomes read ∘ lines) admit (attempt read lines completed) s groups =
      reference (outcomes read ∘ lines) admit s groups.flatten :=
  fast_eq_reference _ _ _ (valid read lines completed) _ _

variable {Key Digest : Type} (hash : Key → Line → Digest)

def withDigest (key : Key) (line : Line) :=
  (read line).map fun record => (hash key line, record)

def records (key : Key) (file : File) :=
  (outcomes (withDigest read hash key) (lines file)).map Prod.snd

-- A prepared segment can supply its digests only to a journal sharing
-- the same keys. A mismatch falls back to decoding the original bytes.
variable (key : Key) (worker : File → Key) (shared : File → Bool)
variable (trusted : ∀ f, shared f = true → worker f = key)

def checked (f : File) :=
  if shared f then
    (attempt (withDigest read hash (worker f)) lines completed f).map (List.map Prod.snd)
  else none

include trusted in
theorem checked_eq (f : File) (data : List (Except Problem (Digest × Record)))
    (ok : checked read lines completed hash worker shared f = some data) :
    data = records read lines hash key f := by
  unfold checked at ok
  split at ok
  · next same =>
    rw [trusted f same] at ok
    obtain ⟨rows, done, rfl⟩ := Option.map_eq_some_iff.mp ok
    rw [valid _ _ _ _ _ done]
    rfl
  · contradiction

include trusted in
theorem digests_eq_reference
    (admit : State → File → List (Except Problem (Digest × Record)) → State)
    (s : State) (groups : List (List (Except Error File))) :
    fast (records read lines hash key) admit (checked read lines completed hash worker shared)
        s groups = reference (records read lines hash key) admit s groups.flatten :=
  fast_eq_reference _ _ _ (checked_eq read lines completed hash key worker shared trusted) _ _

end Segment
end Windows
