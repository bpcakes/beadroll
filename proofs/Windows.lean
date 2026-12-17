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
  cached : Option (Task (Option Data))

variable (prepare : File → Option Data)
variable (sound : ∀ f data, prepare f = some data → data = decode f)

def start (f : File) : Job File Data :=
  ⟨f, some (Task.spawn fun _ => prepare f)⟩

def ready (j : Job File Data) := j.cached.bind Task.get

theorem completedJob (f : File) : ready (start prepare f) = prepare f := rfl

def join (s : State) (j : Job File Data) :=
  match ready j with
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

-- Until another eligible file arrives, keep the first one on the caller.
-- Submitting it later cannot change its contribution to the fold.
variable (eligible : File → Bool)

def submit (j : Job File Data) : Job File Data :=
  if j.cached.isNone && eligible j.file then start prepare j.file else j

include sound in
theorem join_submit (s : State) (j : Job File Data) :
    join decode install s (submit prepare eligible j) = join decode install s j := by
  obtain ⟨f, _ | task⟩ := j
  · unfold submit
    split
    · rw [single decode install prepare sound]
      rfl
    · rfl
  · rfl

include sound in
theorem submit_all (s : State) (jobs : List (Job File Data)) :
    (jobs.map (submit prepare eligible)).foldl (join decode install) s =
      jobs.foldl (join decode install) s := by
  induction jobs generalizing s with
  | nil => rfl
  | cons j js ih =>
    rw [List.map_cons, List.foldl_cons, join_submit decode install prepare sound, ih]
    rfl

inductive Pool where
  | waiting
  | active
  | serial

def Pool.isSerial : Pool → Bool
  | .serial => true
  | _ => false

-- Draining gives the sequential state of all files received so far.
structure Buffer (State File Data : Type) where
  state : State
  pending : List (Job File Data)
  pool : Pool

def drain (b : Buffer State File Data) := b.pending.foldl (join decode install) b.state

def first (b : Buffer State File Data) : Buffer State File Data :=
  match b.pending with
  | [] => b
  | job :: rest => ⟨join decode install b.state job, rest, b.pool⟩

theorem drain_first (b : Buffer State File Data) :
    drain decode install (first decode install b) = drain decode install b := by
  obtain ⟨s, _ | ⟨j, js⟩, p⟩ := b <;> rfl

theorem length_first (b : Buffer State File Data) :
    (first decode install b).pending.length = b.pending.length - 1 := by
  obtain ⟨s, _ | ⟨j, js⟩, p⟩ := b <;> rfl

-- `started` models whether lazy worker creation spawned at least one thread.
variable (started : Bool)

def enqueue (b : Buffer State File Data) (f : File) : Buffer State File Data :=
  let j : Job File Data := ⟨f, none⟩
  match b.pool with
  | .active =>
    ⟨b.state, b.pending ++ [submit prepare eligible j], .active⟩
  | .waiting =>
    if eligible f && b.pending.any (fun p => eligible p.file) then
      if started then
        ⟨b.state, (b.pending ++ [j]).map (submit prepare eligible), .active⟩
      else
        ⟨step decode install (drain decode install b) f, [], .serial⟩
    else
      ⟨b.state, b.pending ++ [j], .waiting⟩
  | .serial =>
    ⟨step decode install (drain decode install b) f, [], .serial⟩

theorem length_enqueue (b : Buffer State File Data) (f : File) :
    (enqueue decode install prepare eligible started b f).pending.length ≤ b.pending.length + 1 := by
  obtain ⟨_, ps, p⟩ := b
  cases p with
  | active => simp [enqueue]
  | serial => simp [enqueue]
  | waiting =>
    unfold enqueue
    dsimp only
    split
    · split <;> simp
    · simp

include sound in
theorem drain_enqueue (b : Buffer State File Data) (f : File) :
    drain decode install (enqueue decode install prepare eligible started b f) =
      step decode install (drain decode install b) f := by
  obtain ⟨_, ps, p⟩ := b
  cases p with
  | active =>
    simp only [enqueue, drain, List.foldl_append, List.foldl_cons, List.foldl_nil,
      join_submit decode install prepare sound]
    rfl
  | serial => rfl
  | waiting =>
    unfold enqueue
    dsimp only
    split
    · split
      · simp only [drain, submit_all decode install prepare sound,
          List.foldl_append, List.foldl_cons, List.foldl_nil]
        rfl
      · rfl
    · simp only [drain, List.foldl_append, List.foldl_cons, List.foldl_nil]
      rfl

variable (capacity : Nat) (fits : File → Bool)

def push (b : Buffer State File Data) (f : File) : Buffer State File Data :=
  if capacity = 0 ∨ b.pool.isSerial = true ∨ fits f = false ∨
      (eligible f = false ∧ b.pending.isEmpty) then
    ⟨step decode install (drain decode install b) f, [], b.pool⟩
  else
    let next := enqueue decode install prepare eligible started b f
    if next.pending.length ≥ capacity then first decode install next else next

theorem space (b : Buffer State File Data) (f : File)
    (room : b.pending.length < max capacity 1) :
    (push decode install prepare eligible started capacity fits b f).pending.length <
      max capacity 1 := by
  unfold push
  split
  · simp only [List.length_nil]
    omega
  · dsimp only
    split
    · have bound := length_enqueue decode install prepare eligible started b f
      rw [length_first]
      omega
    · omega

include sound in
theorem drain_push (b : Buffer State File Data) (f : File) :
    drain decode install (push decode install prepare eligible started capacity fits b f) =
      step decode install (drain decode install b) f := by
  unfold push
  split
  · rfl
  · dsimp only
    split
    · rw [drain_first, drain_enqueue decode install prepare sound]
    · rw [drain_enqueue decode install prepare sound]

def loop (b : Buffer State File Data) : List (Except Error File) → Readout State Error
  | [] => ⟨drain decode install b, none⟩
  | .error e :: _ => ⟨drain decode install b, some e⟩
  | .ok f :: xs => loop (push decode install prepare eligible started capacity fits b f) xs

include sound in
theorem loop_eq (b : Buffer State File Data) (xs : List (Except Error File)) :
    loop decode install prepare eligible started capacity fits b xs =
      reference decode install (drain decode install b) xs := by
  induction xs generalizing b with
  | nil => rfl
  | cons x xs ih =>
    cases x with
    | error => rfl
    | ok f =>
      rw [loop, ih, drain_push decode install prepare sound, reference]
      rfl

-- `capacity = 0` stands for the direct serial bypass when fewer than
-- `MIN_FILES` segments are listed or `prepare_workers = 0`.
def fast (s : State) (xs : List (Except Error File)) :=
  if capacity = 0 then reference decode install s xs
  else loop decode install prepare eligible started capacity fits ⟨s, [], .waiting⟩ xs

include sound in
theorem fast_eq_reference (s : State) (xs : List (Except Error File)) :
    fast decode install prepare eligible started capacity fits s xs =
      reference decode install s xs := by
  unfold fast
  split
  · rfl
  · exact loop_eq decode install prepare sound eligible started capacity fits _ _

namespace Queue

-- Per-worker FIFO channel accounting for the fast path: enqueueing, peeking
-- the front slotted entry, and popping preserve per-worker submission order.
-- Soundness does not rely solely on channel order because `Segment.checked`
-- independently verifies both digest-key and input-bytes identity.
variable {Job : Type} (slot : Job → Option Nat)

def contents (files : List Job) (i : Nat) := files.filter (fun f => slot f == some i)

theorem enqueue (files : List Job) (f : Job) (i : Nat) :
    contents slot (files ++ [f]) i =
      if slot f = some i then contents slot files i ++ [f] else contents slot files i := by
  by_cases same : slot f = some i
  · simp [contents, same]
  · simp [contents, same]

theorem first (f : Job) (files : List Job) (i : Nat) (sent : slot f = some i) :
    contents slot (f :: files) i = f :: contents slot files i := by
  simp [contents, sent]

theorem pop (f : Job) (files : List Job) (i : Nat) :
    (if slot f = some i then (contents slot (f :: files) i).tail
     else contents slot (f :: files) i) = contents slot files i := by
  by_cases same : slot f = some i
  · simp [same, first slot f files i same]
  · simp [contents, same]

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
    fast (outcomes read ∘ lines) admit (attempt read lines completed)
        eligible started capacity fits s xs =
      reference (outcomes read ∘ lines) admit s xs :=
  fast_eq_reference _ _ _ (valid read lines completed) _ _ _ _ _ _

variable {Key Digest : Type} (hash : Key → Line → Digest)

def withDigest (key : Key) (line : Line) :=
  (read line).map fun record => (hash key line, record)

def records (key : Key) (file : File) :=
  (outcomes (withDigest read hash key) (lines file)).map Prod.snd

-- A prepared segment can supply its records only when both its digest keys
-- and its input bytes share identity with the reader and queued file.
-- Any mismatch (including a misaligned worker reply) falls back to decoding
-- the queued file's original bytes.
variable (key : Key) (worker : File → Key) (replied : File → File)
variable (shared sameFile : File → Bool)
variable (trusted : ∀ f, shared f = true → worker f = key)
variable (matched : ∀ f, sameFile f = true → replied f = f)

def checked (f : File) :=
  if shared f then
    if sameFile f then
      (attempt (withDigest read hash (worker f)) lines completed (replied f)).map (List.map Prod.snd)
    else none
  else none

include trusted matched in
theorem checked_eq (f : File) (data : List (Except Problem (Digest × Record)))
    (ok : checked read lines completed hash worker replied shared sameFile f = some data) :
    data = records read lines hash key f := by
  unfold checked at ok
  split at ok
  · next sameKey =>
    split at ok
    · next sameBytes =>
      rw [trusted f sameKey, matched f sameBytes] at ok
      obtain ⟨rows, done, rfl⟩ := Option.map_eq_some_iff.mp ok
      rw [valid _ _ _ _ _ done]
      rfl
    · contradiction
  · contradiction

include trusted matched in
theorem digests_eq_reference
    (admit : State → File → List (Except Problem (Digest × Record)) → State)
    (s : State) (xs : List (Except Error File)) :
    fast (records read lines hash key) admit
        (checked read lines completed hash worker replied shared sameFile)
        eligible started capacity fits s xs =
      reference (records read lines hash key) admit s xs :=
  fast_eq_reference _ _ _
    (checked_eq read lines completed hash key worker replied shared sameFile trusted matched)
    _ _ _ _ _ _

end Segment

namespace Fingerprint

def helpers (spare files : Nat) (requested : Bool) :=
  min spare (if requested ∧ 16 ≤ files then 4 else 3)

theorem reserved (cpus files : Nat) (requested : Bool) :
    helpers (cpus - 1) files requested ≤ cpus - 1 :=
  Nat.min_le_left _ _

theorem delegated (spare files : Nat) (requested : Bool) :
    3 < helpers spare files requested ↔ requested = true ∧ 16 ≤ files ∧ 4 ≤ spare := by
  cases requested <;> simp [helpers]
  · omega
  split <;> omega

variable {Key Sum : Type} (key : File → Key) (checksum : File → Option Sum)

abbrev Tracked (State Key Sum : Type) := State × Array (Key × Option Sum)

-- Before moving checksums off the reader, pair each file key with a
-- checksum of the original bytes and admit the files in their input order.
def serial (s : Tracked State Key Sum) (f : File) (d : Data) :=
  (install s.1 f d, s.2.push (key f, checksum f))

def reference (s : Tracked State Key Sum) (xs : List (Except Error File)) :=
  Windows.reference decode (serial install key checksum) s xs

def paired (f : File) := (decode f, checksum f)

def commit (s : Tracked State Key Sum) (f : File) (result : Data × Option Sum) :=
  (install s.1 f result.1, s.2.push (key f, result.2))

theorem pair_inputs (s : Tracked State Key Sum) (xs : List (Except Error File)) :
    Windows.reference (paired decode checksum) (commit install key) s xs =
      reference decode install key checksum s xs := by
  unfold reference
  induction xs generalizing s with
  | nil => rfl
  | cons x xs ih =>
    cases x with
    | error => rfl
    | ok f => exact ih _

-- The identity check gates both the parsed records and their checksum.
variable (replied : File → File) (sameFile : File → Bool)
variable (matched : ∀ f, sameFile f = true → replied f = f)

variable (count : Nat)

def resolve (f actual : File) :=
  let prepared := if 3 < count then checksum actual else none
  prepared.orElse fun _ => checksum f

theorem resolve_self (f : File) : resolve checksum count f f = checksum f := by
  unfold resolve
  split <;> cases checksum f <;> rfl

def worker (f : File) :=
  if sameFile f then
    (prepare (replied f)).map fun d => (d, resolve checksum count f (replied f))
  else none

include sound matched in
theorem worker_eq (f : File) (result : Data × Option Sum)
    (ok : worker prepare checksum replied sameFile count f = some result) :
    result = paired decode checksum f := by
  unfold worker at ok
  split at ok
  · next valid =>
    rw [matched f valid] at ok
    obtain ⟨d, ready, rfl⟩ := Option.map_eq_some_iff.mp ok
    rw [sound f d ready, resolve_self]
    rfl
  · contradiction

def fast (s : Tracked State Key Sum) (xs : List (Except Error File)) :=
  Windows.fast (paired decode checksum) (commit install key)
    (worker prepare checksum replied sameFile count) eligible started capacity fits s xs

include sound matched in
theorem fast_eq_reference (s : Tracked State Key Sum) (xs : List (Except Error File)) :
    fast decode install prepare eligible started capacity fits key checksum replied sameFile count s xs =
      reference decode install key checksum s xs :=
  calc
    _ = Windows.reference (paired decode checksum) (commit install key) s xs :=
      Windows.fast_eq_reference _ _ _ (worker_eq decode prepare sound checksum replied sameFile matched count)
        _ _ _ _ _ _
    _ = _ := pair_inputs decode install key checksum s xs

-- When workers compute checksums, the reader records keys separately.
-- Both streams have one entry per file in the installed prefix.
abbrev Separate (State Key Sum : Type) := State × Array Key × Array (Option Sum)

def append (s : Separate State Key Sum) (f : File) (d : Data × Option Sum) :=
  (install s.1 f d.1, s.2.1.push (key f), s.2.2.push d.2)

def combine (s : Separate State Key Sum) : Tracked State Key Sum :=
  (s.1, s.2.1.zip s.2.2)

def collect (r : Readout (Separate State Key Sum) Error) :
    Readout (Tracked State Key Sum) Error :=
  ⟨combine r.state, r.error⟩

theorem zip_push (keys : Array Key) (sums : Array (Option Sum))
    (h : keys.size = sums.size) (k : Key) (v : Option Sum) :
    (keys.push k).zip (sums.push v) = (keys.zip sums).push (k, v) := by
  apply Array.toList_inj.mp
  have h' : keys.toList.length = sums.toList.length := by simpa using h
  simp only [Array.toList_zip, Array.toList_push, List.zip_append h']
  rfl

theorem combine_append (s : Separate State Key Sum) (h : s.2.1.size = s.2.2.size)
    (f : File) (d : Data × Option Sum) :
    combine (append install key s f d) = commit install key (combine s) f d := by
  simp only [combine, append, commit, zip_push _ _ h]

theorem zip_read (s : Separate State Key Sum) (h : s.2.1.size = s.2.2.size)
    (xs : List (Except Error File)) :
    collect (Windows.reference (paired decode checksum) (append install key) s xs) =
      Windows.reference (paired decode checksum) (commit install key) (combine s) xs := by
  induction xs generalizing s with
  | nil => rfl
  | cons x xs ih =>
    cases x with
    | error => rfl
    | ok f =>
      rw [Windows.reference, Windows.reference, ih _ (by simp [append, h])]
      rw [combine_append install key s h]

def separate (s : Separate State Key Sum) (xs : List (Except Error File)) :=
  collect (Windows.fast (paired decode checksum) (append install key)
    (worker prepare checksum replied sameFile count) eligible started capacity fits s xs)

include sound matched in
theorem separate_eq_reference (s : Separate State Key Sum) (h : s.2.1.size = s.2.2.size)
    (xs : List (Except Error File)) :
    separate decode install prepare eligible started capacity fits key checksum replied sameFile count s xs =
      reference decode install key checksum (combine s) xs := by
  unfold separate
  rw [Windows.fast_eq_reference _ _ _
    (worker_eq decode prepare sound checksum replied sameFile matched count)]
  rw [zip_read decode install key checksum s h, pair_inputs]

end Fingerprint
end Windows
