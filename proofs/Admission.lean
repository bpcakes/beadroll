import Std

namespace Admission

namespace Replica

-- A token represents the identity of an interned string.
abbrev Pool := Std.ExtHashMap String Nat

def intern (pool : Pool) (text : String) : Pool × Nat :=
  match pool[text]? with
  | some token => (pool, token)
  | none => (pool.insert text pool.size, pool.size)

def reuse (pool : Pool) (source : String) (token : Nat) (text : String) :=
  if text = source then (pool, token) else intern pool text

theorem reuse_eq (pool : Pool) (source : String) (token : Nat) (text : String)
    (held : pool[source]? = some token) :
    reuse pool source token text = intern pool text := by
  by_cases same : text = source
  · simp [reuse, same, intern, held]
  · simp [reuse, same]

theorem held (pool : Pool) (text : String) :
    (intern pool text).1[text]? = some (intern pool text).2 := by
  unfold intern
  cases h : pool[text]? <;> simp [h]

def reference (pool : Pool) (source text : String) :=
  intern (intern pool source).1 text

def fast (pool : Pool) (source text : String) :=
  let (p, token) := intern pool source
  reuse p source token text

theorem fast_eq_reference (pool : Pool) (source text : String) :
    fast pool source text = reference pool source text :=
  reuse_eq _ _ _ _ (held pool source)

def step (read : Pool → String → String → Pool × Nat)
    (s : Pool × Array Nat) (line : String × String) :=
  let (next, token) := read s.1 line.1 line.2
  (next, s.2.push token)

theorem fold_eq (pool : Pool) (lines : List (String × String)) :
    lines.foldl (step fast) (pool, #[]) = lines.foldl (step reference) (pool, #[]) := by
  rw [show fast = reference from funext fun p => funext fun s => funext (fast_eq_reference p s)]

end Replica

-- A record has already been decoded and assigned its source and counter.
-- The optional sequence is absent on attempts. Equal IDs need not mean
-- equal records, so the raw log must keep every occurrence.
structure Record where
  id : Nat
  own : Bool
  sequence : Option Nat
  payload : Nat

abbrev Keys := Std.ExtHashSet Nat

structure Journal where
  raw : Array Record
  keys : Keys
  events : Array Record
  unplaced : Keys
  -- Sequenced IDs, newest first. Filtering by machine recovers each chain.
  order : List (Nat × Nat)
  settled : Bool

def defer (s : Journal) (r : Record) : Journal :=
  { s with raw := s.raw.push r, settled := false }

def install (s : Journal) (r : Record) : Journal :=
  let order := match r.sequence with
    | none => s.order
    | some machine => (machine, r.id) :: s.order
  { s with raw := s.raw.push r, events := s.events.push r, order }

def reference (s : Journal) (r : Record) : Journal :=
  let first := !s.keys.contains r.id && !s.unplaced.contains r.id
  let fresh := first && r.own
  if s.settled && fresh then
    install { s with keys := s.keys.insert r.id } r
  else defer s r

def eligible (s : Journal) (r : Record) :=
  s.settled && r.own && !s.unplaced.contains r.id

def guarded (s : Journal) (r : Record) : Journal :=
  if eligible s r && !s.keys.contains r.id then
    install { s with keys := s.keys.insert r.id } r
  else defer s r

theorem reorder (s : Journal) (r : Record) : guarded s r = reference s r := by
  simp only [guarded, eligible, reference, Bool.and_assoc, Bool.and_comm, Bool.and_left_comm]

-- A single entry operation reports occupancy and inserts only on a miss.
def fast (s : Journal) (r : Record) : Journal :=
  if eligible s r then
    let entry := s.keys.containsThenInsert r.id
    let next := { s with keys := entry.2 }
    if entry.1 then defer next r else install next r
  else defer s r

theorem occupied (keys : Keys) (id : Nat) (h : keys.contains id = true) :
    keys.insert id = keys := by
  have found : id ∈ keys := by simpa using h
  ext x
  simp only [Std.ExtHashSet.mem_insert, beq_iff_eq]
  exact ⟨fun p => p.elim (fun eq => eq ▸ found) (fun h => h), Or.inr⟩

theorem fuse (s : Journal) (r : Record) : fast s r = guarded s r := by
  cases h : eligible s r
  · simp [fast, guarded, h]
  · cases e : s.keys.contains r.id
    · simp [fast, guarded, h, e]
    · simp [fast, guarded, h, e, occupied _ _ e]

theorem fast_eq_reference (s : Journal) (r : Record) : fast s r = reference s r :=
  calc
    fast s r = guarded s r := fuse s r
    _ = reference s r := reorder s r

theorem fold_eq (s : Journal) (rs : List Record) :
    rs.foldl fast s = rs.foldl reference s := by
  rw [show fast = reference from funext fun a => funext (fast_eq_reference a)]

end Admission
