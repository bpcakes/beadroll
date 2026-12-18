import Std

namespace FileKeys

variable {Path Key : Type}

-- Each observation includes absence. Equal paths in different positions
-- are kept separate, and a missing key does not shift later observations.
variable (read : Path → Option Key)

def reference (files : List Path) := files.map read

def divide (width : Nat) : Nat → List Path → List (List Path)
  | 0, xs => [xs]
  | _ + 1, [] => []
  | k + 1, x :: xs =>
    (x :: xs).take width :: divide width k ((x :: xs).drop width)

theorem divide_flatten (width spare : Nat) (files : List Path) :
    (divide width spare files).flatten = files := by
  induction spare generalizing files with
  | zero => simp [divide]
  | succ k ih =>
    cases files with
    | nil => rfl
    | cons x xs => rw [divide, List.flatten_cons, ih, List.take_append_drop]

theorem bounded (width spare : Nat) (files : List Path) :
    (divide width spare files).length ≤ spare + 1 := by
  induction spare generalizing files with
  | zero => simp [divide]
  | succ k ih =>
    cases files with
    | nil => simp [divide]
    | cons x xs =>
      rw [divide, List.length_cons]
      exact Nat.succ_le_succ (ih _)

theorem split (groups : List (List Path)) :
    (groups.map (reference read)).flatten = reference read groups.flatten := by
  induction groups with
  | nil => rfl
  | cons g gs ih => simp only [List.map_cons, List.flatten_cons, ih, reference, List.map_append]

variable (ran : List Path → Bool)

abbrev Job (Path Key : Type) := Sum (List Path) (Task (List (Option Key)))

def submit (g : List Path) : Job Path Key :=
  if ran g then .inr (Task.spawn fun _ => reference read g) else .inl g

def finish : Job Path Key → List (Option Key)
  | .inl g => reference read g
  | .inr t => t.get

theorem finish_submit (g : List Path) :
    finish read (submit read ran g) = reference read g := by
  unfold submit
  split <;> rfl

def gather : List (List Path) → List (Option Key)
  | [] => []
  | first :: gs =>
    let jobs := gs.map (submit read ran)
    reference read first ++ (jobs.map (finish read)).flatten

theorem gather_eq (groups : List (List Path)) :
    gather read ran groups = reference read groups.flatten := by
  rw [← split]
  cases groups with
  | nil => rfl
  | cons g gs =>
    simp [gather, List.map_map, Function.comp_def, finish_submit]

def fast (width spare : Nat) (files : List Path) :=
  gather read ran (divide width spare files)

theorem fast_eq_reference (width spare : Nat) (files : List Path) :
    fast read ran width spare files = reference read files := by
  calc
    _ = reference read (divide width spare files).flatten := gather_eq _ _ _
    _ = _ := by rw [divide_flatten]

-- A locked, already populated listing still uses the original reconciliation
-- function. Only a fresh listing can replace the cached paths and keys.
structure Cache (Path Key : Type) where
  held : Option (List Path × List (Option Key))
  dirty : List Path

inductive Lock where
  | locked
  | unlocked

abbrev Observe (Path Key : Type) := List Path → List (Option Key)
abbrev Result (Path Key : Type) := Cache Path Key × List (Option Key)

def keys (merge : Cache Path Key → List Path → Result Path Key)
    (observe : Observe Path Key) (c : Cache Path Key) (files : List Path) :
    Lock → Result Path Key
  | .unlocked => (c, observe files)
  | .locked =>
    match c.held with
    | some (_ :: _, _) => merge c files
    | none | some ([], _) =>
      let ks := observe files
      (⟨some (files, ks), []⟩, ks)

theorem cache_eq (merge : Cache Path Key → List Path → Result Path Key)
    (width spare : Nat) (c : Cache Path Key) (files : List Path) (lock : Lock) :
    keys merge (fast read ran width spare) c files lock =
      keys merge (reference read) c files lock := by
  rw [funext (fast_eq_reference read ran width spare)]

def lanes (n spare : Nat) :=
  min spare (if n < 256 then 0 else if n < 2048 then 1 else 2) + 1

def helpers (n spare : Nat) := lanes n spare - 1

theorem reserved (n spare : Nat) :
    helpers n spare ≤ spare ∧ helpers n spare ≤ 2 := by
  unfold helpers lanes
  split
  · omega
  · split <;> omega

theorem serial (n spare : Nat) (small : spare = 0 ∨ n < 256) :
    helpers n spare = 0 := by
  unfold helpers lanes
  split
  · omega
  · split <;> omega

theorem second (n spare : Nat) :
    helpers n spare = 2 ↔ 2048 ≤ n ∧ 2 ≤ spare := by
  unfold helpers lanes
  split
  · omega
  · split <;> omega

def snapshot (spare : Nat) (files : List Path) : List (Option Key) :=
  let count := lanes files.length spare
  if count < 2 then reference read files else
    fast read ran ((files.length + count - 1) / count) (count - 1) files

theorem snapshot_eq (spare : Nat) (files : List Path) :
    snapshot read ran spare files = reference read files := by
  simp [snapshot, fast_eq_reference]

theorem keys_eq_reference (merge : Cache Path Key → List Path → Result Path Key)
    (spare : Nat) (c : Cache Path Key) (files : List Path) (lock : Lock) :
    keys merge (snapshot read ran spare) c files lock =
      keys merge (reference read) c files lock := by
  rw [funext (snapshot_eq read ran spare)]

end FileKeys
