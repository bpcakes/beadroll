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

def step (s : State) (f : File) := install s f (decode f)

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

-- Draining gives the sequential state of all files received so far.
structure Buffer (State File Data : Type) where
  state : State
  pending : List (Job File Data)

def drain (b : Buffer State File Data) := b.pending.foldl (join decode install) b.state

def first (b : Buffer State File Data) : Buffer State File Data :=
  match b.pending with
  | [] => b
  | job :: rest => ⟨join decode install b.state job, rest⟩

theorem drain_first (b : Buffer State File Data) :
    drain decode install (first decode install b) = drain decode install b := by
  obtain ⟨s, _ | ⟨j, js⟩⟩ := b <;> rfl

theorem length_first (b : Buffer State File Data) :
    (first decode install b).pending.length = b.pending.length - 1 := by
  obtain ⟨s, _ | ⟨j, js⟩⟩ := b <;> rfl

variable (capacity : Nat) (eligible : File → Bool)

def push (b : Buffer State File Data) (f : File) : Buffer State File Data :=
  if capacity = 0 ∨ eligible f = false then
    ⟨step decode install (drain decode install b) f, []⟩
  else
    let next : Buffer State File Data := ⟨b.state, b.pending ++ [start prepare f]⟩
    if next.pending.length ≥ capacity then first decode install next else next

-- No submission can exceed the limit. A zero limit starts no jobs.
theorem space (b : Buffer State File Data) (f : File)
    (room : b.pending.length < max capacity 1) :
    (push decode install prepare capacity eligible b f).pending.length < max capacity 1 := by
  unfold push
  split
  · simp only [List.length_nil]
    omega
  · dsimp only
    split
    · rw [length_first]
      simpa using room
    · simp_all <;> omega

include sound in
theorem drain_push (b : Buffer State File Data) (f : File) :
    drain decode install (push decode install prepare capacity eligible b f) =
      step decode install (drain decode install b) f := by
  unfold push
  split
  · rfl
  · dsimp only
    split
    · rw [drain_first]
      simp [drain, single decode install prepare sound]
    · simp [drain, single decode install prepare sound]

def loop (b : Buffer State File Data) : List (Except Error File) → Readout State Error
  | [] => ⟨drain decode install b, none⟩
  | .error e :: _ => ⟨drain decode install b, some e⟩
  | .ok f :: xs => loop (push decode install prepare capacity eligible b f) xs

include sound in
theorem loop_eq (b : Buffer State File Data) (xs : List (Except Error File)) :
    loop decode install prepare capacity eligible b xs =
      reference decode install (drain decode install b) xs := by
  induction xs generalizing b with
  | nil => rfl
  | cons x xs ih =>
    cases x with
    | error => rfl
    | ok f =>
      rw [loop, ih, drain_push decode install prepare sound, reference]
      rfl

def fast (s : State) (xs : List (Except Error File)) :=
  loop decode install prepare capacity eligible ⟨s, []⟩ xs

include sound in
theorem fast_eq_reference (s : State) (xs : List (Except Error File)) :
    fast decode install prepare capacity eligible s xs = reference decode install s xs :=
  loop_eq decode install prepare sound capacity eligible _ _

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
    (s : State) (xs : List (Except Error File)) :
    fast (outcomes read ∘ lines) admit (attempt read lines completed) capacity eligible s xs =
      reference (outcomes read ∘ lines) admit s xs :=
  fast_eq_reference _ _ _ (valid read lines completed) _ _ _ _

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
    (s : State) (xs : List (Except Error File)) :
    fast (records read lines hash key) admit (checked read lines completed hash worker shared)
        capacity eligible s xs = reference (records read lines hash key) admit s xs :=
  fast_eq_reference _ _ _ (checked_eq read lines completed hash key worker shared trusted) _ _ _ _

end Segment
end Windows
