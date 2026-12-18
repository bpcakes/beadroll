import Std

namespace ClaimReads

variable {Path Payload State Error : Type}

-- A payload is the stable observation for this path, including any read error.
variable (read : Path → Payload) (install : State → Path → Payload → Except Error State)

def reference (s : State) : List Path → Except Error State
  | [] => .ok s
  | p :: ps => do reference (← install s p (read p)) ps

def drain (rest : List Path) (resume : State → Except Error State) (s : State) :
    List Path → List Payload → Except Error State
  | [], _ => resume s
  | p :: ps, [] => reference read install s ((p :: ps) ++ rest)
  | p :: ps, v :: vs => do drain rest resume (← install s p v) ps vs

theorem drain_prefix (rest : List Path) (resume : State → Except Error State)
    (tail : ∀ s, resume s = reference read install s rest)
    (s : State) (files : List Path) (n : Nat) :
    drain read install rest resume s files ((files.take n).map read) =
      reference read install s (files ++ rest) := by
  induction files generalizing n s with
  | nil => exact tail s
  | cons p ps ih =>
    cases n with
    | zero => rfl
    | succ n =>
      simp only [List.take_succ_cons, List.map_cons, drain, List.cons_append, reference]
      exact congrArg (fun k => (install s p (read p)).bind k) (funext fun s => ih s n)

abbrev Job (Payload : Type) := Task (List Payload)
abbrev Queues (Payload : Type) := Nat → List (Job Payload)

def put (i : Nat) (js : List (Job Payload)) (qs : Queues Payload) : Queues Payload :=
  fun j => if j = i then js else qs j

theorem restore (i : Nat) (work : Job Payload) (qs : Queues Payload) :
    put i (qs i) (put i (work :: qs i) qs) = qs := by
  funext j
  simp only [put]
  split <;> simp_all

variable (prepared : List Path → Nat) (worker : Nat → Nat)

def submit (ps : List Path) : Job Payload :=
  Task.spawn fun _ => (ps.take (prepared ps)).map read

def scatter (k : Nat) : List (List Path) → Queues Payload
  | [] => fun _ => []
  | ps :: groups =>
    let qs := scatter (k + 1) groups
    let i := worker k
    put i (submit read prepared ps :: qs i) qs

def gather (k : Nat) (qs : Queues Payload) (s : State) :
    List (List Path) → Except Error State
  | [] => .ok s
  | ps :: groups =>
    let i := worker k
    match qs i with
    | [] => reference read install s (ps ++ groups.flatten)
    | task :: tail =>
      let remaining := put i tail qs
      let resume := fun t => gather (k + 1) remaining t groups
      drain read install groups.flatten resume s ps task.get

theorem gather_scatter (s : State) (k : Nat) (groups : List (List Path)) :
    gather read install worker k (scatter read prepared worker k groups) s groups =
      reference read install s groups.flatten := by
  induction groups generalizing s k with
  | nil => rfl
  | cons ps groups ih =>
    rw [scatter, gather, List.flatten_cons]
    dsimp only
    have front (i : Nat) (job : Job Payload) (qs : Queues Payload) :
        put i (job :: qs i) qs i = job :: qs i := by simp [put]
    rw [front]
    dsimp only
    rw [restore]
    exact drain_prefix read install groups.flatten _ (fun t => ih t (k + 1)) s ps (prepared ps)

def divide (width : Nat) : Nat → List Path → List (List Path)
  | 0, xs => [xs]
  | _ + 1, [] => []
  | n + 1, x :: xs =>
    (x :: xs).take width :: divide width n ((x :: xs).drop width)

theorem divide_flatten (width n : Nat) (files : List Path) :
    (divide width n files).flatten = files := by
  induction n generalizing files with
  | zero => simp [divide]
  | succ n ih =>
    cases files with
    | nil => rfl
    | cons x xs => rw [divide, List.flatten_cons, ih, List.take_append_drop]

def helpers (spare files : Nat) :=
  if files < 128 then 0
  else if files < 16384 then min spare 3
  else min spare 8

theorem reserved (spare files : Nat) :
    helpers spare files ≤ spare ∧ helpers spare files ≤ 8 := by
  unfold helpers
  split
  · omega
  · split <;> omega

theorem short (spare files : Nat) (h : files < 16384) :
    helpers spare files ≤ 3 := by
  simp only [helpers, h, ↓reduceIte]
  split <;> omega

theorem serial (spare files : Nat) :
    helpers spare files = 0 ↔ spare = 0 ∨ files < 128 := by
  unfold helpers
  split
  · omega
  · split <;> omega

def page (count : Nat) (s : State) (files : List Path) :=
  if count = 0 then reference read install s files else
    let groups := divide 16 files.length files
    let slot := fun k => k % count
    gather read install slot 0 (scatter read prepared slot 0 groups) s groups

theorem page_eq_reference (count : Nat) (s : State) (files : List Path) :
    page read install prepared count s files = reference read install s files := by
  simp [page, gather_scatter, divide_flatten]

theorem reference_append (s : State) (xs ys : List Path) :
    reference read install s (xs ++ ys) =
      (reference read install s xs).bind (fun t => reference read install t ys) := by
  induction xs generalizing s with
  | nil => rfl
  | cons p ps ih =>
    simp only [List.cons_append, reference]
    cases install s p (read p) with
    | error => rfl
    | ok t => exact ih t

-- A short read resumes serially. The two measured durations can be arbitrary.
def next (limit : Nat) : Option (Nat × Nat) → Nat
  | none => 0
  | some (waiting, installing) => if waiting > 4 * installing then limit else min 3 limit

theorem next_le (limit : Nat) (obs : Option (Nat × Nat)) : next limit obs ≤ limit := by
  cases obs with
  | none => exact Nat.zero_le _
  | some pair =>
    rcases pair with ⟨waiting, installing⟩
    simp only [next]
    split <;> omega

theorem enough (limit waiting installing : Nat) (h : waiting ≤ 4 * installing) :
    next limit (some (waiting, installing)) ≤ 3 := by
  simp only [next]
  split <;> omega

theorem sample_fits (spare files : Nat) (h : 3 < helpers spare files) :
    3 < spare ∧ 16 * 96 ≤ files := by
  unfold helpers at h
  split at h
  · omega
  · split at h <;> omega

def phases (limit : Nat) (obs : Option (Nat × Nat)) :=
  if limit ≤ 3 then (0, limit) else (3, next limit obs)

theorem phases_le (limit : Nat) (obs : Option (Nat × Nat)) :
    max (phases limit obs).1 (phases limit obs).2 ≤ limit := by
  have rest := next_le limit obs
  unfold phases
  split <;> simp only <;> omega

theorem slot_lt (k helpers : Nat) (h : 0 < helpers) : k % helpers < helpers :=
  Nat.mod_lt _ h

-- One packet queued and one being filled per reader, plus the packet in use.
theorem payload_bound (spare files packets bytes : Nat) (obs : Option (Nat × Nat))
    (queue : packets ≤ 2 * max (phases (helpers spare files) obs).1
      (phases (helpers spare files) obs).2 + 1)
    (sizes : bytes ≤ packets * 16 * 65536) :
    bytes ≤ 17 * 16 * 65536 := by
  have cap := (reserved spare files).2
  have peak := phases_le (helpers spare files) obs
  have packets_le : packets ≤ 17 := by omega
  exact Nat.le_trans sizes (Nat.mul_le_mul_right 65536 (Nat.mul_le_mul_right 16 packets_le))

def fast (spare : Nat) (obs : Option (Nat × Nat)) (s : State) (files : List Path) :=
  let work := phases (helpers spare files.length) obs
  if work.1 = 0 then page read install prepared work.2 s files else do
    let middle ← page read install prepared work.1 s (files.take (16 * 96))
    page read install prepared work.2 middle (files.drop (16 * 96))

theorem fast_eq_reference (spare : Nat) (obs : Option (Nat × Nat)) (s : State) (files : List Path) :
    fast read install prepared spare obs s files = reference read install s files := by
  unfold fast
  dsimp only
  split
  · exact page_eq_reference ..
  · simp only [page_eq_reference]
    exact (reference_append read install s (files.take (16 * 96))
      (files.drop (16 * 96))).symm.trans
      (congrArg (reference read install s) (List.take_append_drop _ _))

end ClaimReads
