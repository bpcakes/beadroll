fn catch_alls(name: &str, text: &str) -> Vec<String> {
    let every = regex_lite::Regex::new(
        r"^\s*except\s*(?::|\([^)]*\b(?:Base)?Exception\b|(?:Base)?Exception\b)",
    )
    .expect("the pattern compiles");
    (text.lines().enumerate())
        .filter(|(_, line)| every.is_match(line))
        .map(|(at, _)| format!("{name}:{}", at + 1))
        .collect()
}

#[test]
fn python_names_the_exceptions_it_catches() {
    let found: Vec<String> = (super::sources(&["*.py"], "infra/drive.py").iter())
        .flat_map(|(name, text)| catch_alls(name, text))
        .collect();
    assert!(
        found.is_empty(),
        "name the exceptions expected there:\n{}",
        found.join("\n")
    );
}

#[test]
fn a_catch_all_is_found_and_a_named_exception_is_not() {
    let text = "try:\n    x()\nexcept:\n    pass\n    except Exception as error:\n\
                except (Exception, OSError):\nexcept BaseException:\nexcept ExceptionGroup:\n\
                except (ValueError, KeyError):\nexcept OSError:\n# except Exception\n\
                print(\"except Exception\")\nexcept (OSError, Exception):\n";
    assert_eq!(
        catch_alls("x.py", text),
        ["x.py:3", "x.py:5", "x.py:6", "x.py:7", "x.py:13"]
    );
}
