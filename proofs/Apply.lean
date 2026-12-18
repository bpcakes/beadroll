import Std

namespace Apply

structure Issue (α : Type) where
  body : α
  updated : String
  place : Option Nat

structure Store (α β : Type) where
  position : Nat → Option Nat
  rows : Array (Issue α)
  marks : Array Nat
  orphans : Nat
  other : β

structure Effect (α β : Type) where
  row : Issue α
  other : β
  applied : Bool

-- After init and create dispatch, a handler can edit only its own issue and side state.
structure Event (α β : Type) where
  target : Option Nat
  run : Issue α → β → Effect α β
  imported : Bool
  time : String
  place : Option Nat

variable {α β : Type}

def find (s : Store α β) (target : Option Nat) : Option (Nat × Issue α) := do
  let key ← target
  let i ← s.position key
  return (i, ← s.rows[i]?)

def mark (marks : Array Nat) (i : Nat) :=
  marks.modify (i / 64) fun word => word ||| (1 <<< (i % 64))

def put (s : Store α β) (i : Nat) (row : Issue α) (other : β) : Store α β :=
  {s with rows := s.rows.setIfInBounds i row, marks := mark s.marks i, other}

def orphan (s : Store α β) := ({s with orphans := s.orphans + 1}, false)

def stamp (e : Event α β) (row : Issue α) : Issue α :=
  {row with updated := if e.imported then row.updated else e.time,
            place := e.place.orElse fun _ => row.place}

def edit (s : Store α β) (e : Event α β) : Store α β × Bool :=
  if (find s e.target).isSome then
    match find s e.target with
    | some (i, issue) =>
      let r := e.run issue s.other
      (put s i r.row r.other, r.applied)
    | none => (s, false)
  else orphan s

def reference (s : Store α β) (e : Event α β) : Store α β × Bool :=
  let (after, applied) := edit s e
  if applied then
    match find after e.target with
    | some (i, issue) => (put after i (stamp e issue) after.other, true)
    | none => (after, true)
  else (after, false)

theorem mark_twice (marks : Array Nat) (i : Nat) :
    mark (mark marks i) i = mark marks i := by
  apply Array.ext_getElem?
  intro j
  simp only [mark, Array.getElem?_modify]
  split
  · cases marks[j]? <;> simp [Nat.or_assoc]
  · rfl

theorem read_after_put {s : Store α β} {target : Option Nat} {i : Nat} {old : Issue α}
    (h : find s target = some (i, old)) (row : Issue α) (other : β) :
    find (put s i row other) target = some (i, row) := by
  cases target with
  | none => simp [find] at h
  | some key =>
    cases pos : s.position key with
    | none => simp [find, pos] at h
    | some atKey =>
      cases read : s.rows[atKey]? with
      | none => simp [find, pos, read] at h
      | some found =>
        simp [find, pos, read] at h
        obtain ⟨bound, _⟩ := Array.getElem?_eq_some_iff.mp read
        simp [find, put, pos, Array.getElem?_setIfInBounds, ← h.1, bound]

theorem put_twice (s : Store α β) (i : Nat) (a b : Issue α) (other : β) :
    put (put s i a other) i b other = put s i b other := by
  simp [put, mark_twice, Array.setIfInBounds_setIfInBounds]

def fast (s : Store α β) (e : Event α β) : Store α β × Bool :=
  match find s e.target with
  | none => orphan s
  | some (i, issue) =>
    let r := e.run issue s.other
    let final := if r.applied then stamp e r.row else r.row
    (put s i final r.other, r.applied)

theorem fast_eq_reference (s : Store α β) (e : Event α β) : fast s e = reference s e := by
  cases found : find s e.target with
  | none => simp [fast, reference, edit, found, orphan]
  | some result =>
    obtain ⟨i, issue⟩ := result
    cases applied : (e.run issue s.other).applied
    · simp [fast, reference, edit, found, applied]
    · simp [fast, reference, edit, found, applied, read_after_put found]
      exact (put_twice ..).symm

def replay (step : Store α β → Event α β → Store α β × Bool) (start : Store α β)
    (events : List (Event α β)) : Store α β :=
  events.foldl (fun s e => (step s e).1) start

theorem replay_eq (s : Store α β) (events : List (Event α β)) :
    replay fast s events = replay reference s events := by
  have same : @fast α β = reference := funext fun s => funext (fast_eq_reference s)
  rw [same]

end Apply
