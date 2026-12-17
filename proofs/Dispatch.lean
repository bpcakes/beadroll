import Std

namespace Dispatch

structure Command (α : Type) where
  name : String
  options : α

variable {α β Token Result : Type}

def compile (build : Command α → β) (cmd : Command α) : Command β :=
  ⟨cmd.name, build cmd⟩

def lookup (key : Option String) (table : List (Command α)) : Option (Command α) :=
  key.bind fun name => table.find? (fun cmd => cmd.name == name)

-- Only an exact first word fixes the command. Root parsing, including
-- suggestions and leading global options, can inspect the complete table.
structure Parser (Token β Result : Type) where
  decode : Token → Option String
  root : List (Command β) → List Token → Result
  selected : Command β → List Token → Result

def run (p : Parser Token β Result) (table : List (Command β)) (args : List Token) : Result :=
  match lookup (args.head?.bind p.decode) table with
  | none => p.root table args
  | some cmd => p.selected cmd args

def reference (p : Parser Token β Result) (build : Command α → β)
    (table : List (Command α)) (args : List Token) : Result :=
  run p (table.map (compile build)) args

def narrow (key : Option String) (table : List (Command α)) : List (Command α) :=
  match lookup key table with
  | none => table
  | some cmd => [cmd]

def fast (p : Parser Token β Result) (build : Command α → β)
    (table : List (Command α)) (args : List Token) : Result :=
  run p ((narrow (args.head?.bind p.decode) table).map (compile build)) args

theorem lookup_compile (build : Command α → β) (key : Option String)
    (table : List (Command α)) :
    lookup key (table.map (compile build)) = (lookup key table).map (compile build) := by
  cases key with
  | none => rfl
  | some name => simp [lookup, Function.comp_def, compile]

theorem lookup_narrow (key : Option String) (table : List (Command α)) :
    lookup key (narrow key table) = lookup key table := by
  unfold narrow
  cases found : lookup key table with
  | none => exact found
  | some cmd =>
    cases key with
    | none => contradiction
    | some name =>
      have same : (cmd.name == name) = true := List.find?_some
        (p := fun c : Command α => c.name == name) (l := table) found
      simpa [lookup] using same

theorem run_narrow (p : Parser Token β Result) (table : List (Command β))
    (args : List Token) :
    run p (narrow (args.head?.bind p.decode) table) args = run p table args := by
  unfold run
  rw [lookup_narrow]
  cases found : lookup (args.head?.bind p.decode) table with
  | none => simp [narrow, found]
  | some => rfl

theorem narrow_compile (build : Command α → β) (key : Option String)
    (table : List (Command α)) :
    narrow key (table.map (compile build)) = (narrow key table).map (compile build) := by
  unfold narrow
  rw [lookup_compile]
  cases lookup key table <;> rfl

theorem reference_eq_fast (p : Parser Token β Result) (build : Command α → β)
    (table : List (Command α)) (args : List Token) :
    reference p build table args = fast p build table args := by
  calc
    reference p build table args = run p (table.map (compile build)) args := rfl
    _ = run p (narrow (args.head?.bind p.decode) (table.map (compile build))) args :=
      (run_narrow p _ args).symm
    _ = fast p build table args := by rw [narrow_compile]; rfl

theorem builds_one (build : Command α → β) (key : Option String)
    (table : List (Command α)) (cmd : Command α) (found : lookup key table = some cmd) :
    (narrow key table).map (compile build) = [compile build cmd] := by
  simp [narrow, found]

end Dispatch
