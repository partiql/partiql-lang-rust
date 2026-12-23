use partiql_eval::eval::Evaluated;
use partiql_value::datum::DatumLower;
use partiql_value::{Bag, EqualityValue, List, NullableEq, Tuple, Value};
use std::borrow::Cow;

use partiql_extension_ion::decode::{IonDecoderBuilder, IonDecoderConfig};
use partiql_extension_ion::Encoding;

#[allow(dead_code)]
#[derive(Debug, Ord, PartialOrd)]
pub(crate) struct TestValue {
    pub value: Value,
}

impl Eq for TestValue {}

impl PartialEq for TestValue {
    fn eq(&self, other: &Self) -> bool {
        result_matches(&self.value, &other.value)
    }
}

/// Whether an actual result matches an expected value. A port of PLK 1.9.0's `resultMatches`
/// (`test/partiql-tests-runner/src/test/kotlin/org/partiql/runner/util/ResultMatch.kt`).
///
/// When neither side holds a value of type JSON, the values compare as they always have, with
/// `NullableEq` where NULL equals NULL and NaN equals NaN. That comparison also counts MISSING as
/// equal to NULL, at the top and nested in a list, bag or tuple. Otherwise the values go through [`deep_matches`],
/// which keeps NULL and MISSING apart at every depth.
///
/// PLK checks only the expected side for JSON. This checks both, so that `==` stays symmetric.
/// The results are the same: PLK's comparator then fails on the JSON in the result, and
/// [`deep_matches`] fails too.
pub(crate) fn result_matches(actual: &Value, expected: &Value) -> bool {
    if !holds_json(actual) && !holds_json(expected) {
        // When testing, we need NaN == NaN and NULL == NULL in order to assert test success properly
        let wrap_value = EqualityValue::<'_, true, true, Value>;
        return NullableEq::eq(&wrap_value(actual), &wrap_value(expected)) == Value::Boolean(true);
    }
    deep_matches(actual, expected)
}

/// A variant as the value it lowers to, as PLK lowers one before matching. A variant that fails
/// to lower stays as it is, and compares as a variant.
fn lower_variant(v: &Value) -> Cow<'_, Value> {
    match v {
        Value::Variant(_) => v.lower().unwrap_or(Cow::Borrowed(v)),
        _ => Cow::Borrowed(v),
    }
}

/// Whether `v` is, or contains at any depth, a value of type JSON.
fn holds_json(v: &Value) -> bool {
    match lower_variant(v).as_ref() {
        Value::Json(_) => true,
        Value::List(l) => l.iter().any(holds_json),
        Value::Bag(b) => b.iter().any(holds_json),
        Value::Tuple(t) => t.values().any(holds_json),
        _ => false,
    }
}

/// The match of two values when one of them holds JSON (`ResultMatch.kt:51-71`).
///
/// MISSING matches only MISSING, and NULL matches only NULL. Two values of type JSON match by
/// `JsonItem`'s `==`, which is PLK's matcher rule, and a value of type JSON matches no other type.
/// A list matches element by element. A bag and a tuple split into the parts that hold JSON and
/// the rest, as [`elements_match`] and [`fields_match`] do. Any other value compares by
/// canonical equality (`eqg`, with NULL and MISSING apart and exact numbers), not with
/// `NullableEq`, which counts a nested NULL as equal to a nested MISSING.
fn deep_matches(actual: &Value, expected: &Value) -> bool {
    let (a, e) = (lower_variant(actual), lower_variant(expected));
    match (a.as_ref(), e.as_ref()) {
        (Value::Missing, e) | (e, Value::Missing) => matches!(e, Value::Missing),
        (Value::Null, e) | (e, Value::Null) => matches!(e, Value::Null),
        (Value::Json(a), Value::Json(e)) => a == e,
        (Value::Json(_), _) | (_, Value::Json(_)) => false,
        (Value::List(a), Value::List(e)) => {
            a.len() == e.len() && a.iter().zip(e.iter()).all(|(x, y)| deep_matches(x, y))
        }
        (Value::Bag(a), Value::Bag(e)) => elements_match(a, e),
        (Value::Tuple(a), Value::Tuple(e)) => fields_match(a, e),
        (Value::List(_) | Value::Bag(_) | Value::Tuple(_), _)
        | (_, Value::List(_) | Value::Bag(_) | Value::Tuple(_)) => false,
        (a, e) => canonical_eq(a, e),
    }
}

/// Canonical equality of two values: the equality of the elements of a list, which is `eqg`
/// with NULL and MISSING apart, NaN equal to NaN, and exact numbers.
fn canonical_eq(a: &Value, e: &Value) -> bool {
    List::from(vec![a.clone()]) == List::from(vec![e.clone()])
}

/// A bag's elements (`ResultMatch.kt:77-82`). Those without JSON compare as one bag, by
/// canonical equality. Those with JSON match as a multiset with [`unordered_matches`].
fn elements_match(a: &Bag, e: &Bag) -> bool {
    let (a_json, a_rest): (Vec<&Value>, Vec<&Value>) = a.iter().partition(|v| holds_json(v));
    let (e_json, e_rest): (Vec<&Value>, Vec<&Value>) = e.iter().partition(|v| holds_json(v));
    let rest = |vs: Vec<&Value>| {
        let lowered = vs.into_iter().map(|v| lower_variant(v).into_owned());
        Bag::from(lowered.collect::<Vec<_>>())
    };
    rest(a_rest) == rest(e_rest) && unordered_matches(&a_json, &e_json, |x, y| deep_matches(x, y))
}

/// A tuple's fields, split as [`elements_match`] splits a bag's elements (`ResultMatch.kt:87-92`).
/// The fields with JSON match by name and value.
fn fields_match(a: &Tuple, e: &Tuple) -> bool {
    type Field<'a> = (&'a String, &'a Value);
    let (a_json, a_rest): (Vec<Field<'_>>, Vec<Field<'_>>) =
        a.pairs().partition(|(_, v)| holds_json(v));
    let (e_json, e_rest): (Vec<Field<'_>>, Vec<Field<'_>>) =
        e.pairs().partition(|(_, v)| holds_json(v));
    let rest = |fs: Vec<Field<'_>>| {
        fs.into_iter()
            .map(|(k, v)| (k.as_str(), lower_variant(v).into_owned()))
            .collect::<Tuple>()
    };
    rest(a_rest) == rest(e_rest)
        && unordered_matches(&a_json, &e_json, |(xk, xv), (yk, yv)| {
            xk == yk && deep_matches(xv, yv)
        })
}

/// Whether `a` and `e` match as multisets under `matches`: a perfect matching found with Kuhn's
/// maximum bipartite matching, as in PLK (`ResultMatch.kt:148-165`), so the answer is right even
/// when `matches` is not an equivalence. It searches for each augmenting path with its own stack,
/// not by recursion, so a long list can't overflow the call stack.
fn unordered_matches<T>(a: &[T], e: &[T], matches: impl Fn(&T, &T) -> bool) -> bool {
    if a.len() != e.len() {
        return false;
    }
    // candidates[j] lists the elements of `a` that match e[j].
    let candidates: Vec<Vec<usize>> = e
        .iter()
        .map(|y| (0..a.len()).filter(|&i| matches(&a[i], y)).collect())
        .collect();
    // matched_to[i] is the element of `e` that a[i] is matched to.
    let mut matched_to: Vec<Option<usize>> = vec![None; a.len()];
    for start in 0..e.len() {
        let mut visited = vec![false; a.len()];
        // Each frame is an element of `e` and the next candidate to try for it. path[k] is the
        // element of `a` that frame k tries, so path has one entry per frame above the first.
        let mut stack: Vec<(usize, usize)> = vec![(start, 0)];
        let mut path: Vec<usize> = Vec::new();
        let found = loop {
            let Some(top) = stack.len().checked_sub(1) else {
                break false;
            };
            let (j, next) = stack[top];
            let Some(&i) = candidates[j].get(next) else {
                stack.pop();
                path.pop();
                continue;
            };
            stack[top].1 += 1;
            if visited[i] {
                continue;
            }
            visited[i] = true;
            path.push(i);
            match matched_to[i] {
                None => break true,
                Some(other) => stack.push((other, 0)),
            }
        };
        if !found {
            return false;
        }
        // Flip the augmenting path: frame k's element of `e` takes path[k].
        for (&(j, _), &i) in stack.iter().zip(path.iter()) {
            matched_to[i] = Some(j);
        }
    }
    true
}

impl From<Value> for TestValue {
    fn from(value: Value) -> Self {
        TestValue { value }
    }
}

impl From<Evaluated> for TestValue {
    fn from(value: Evaluated) -> Self {
        value.result.into()
    }
}

impl From<&str> for TestValue {
    fn from(contents: &str) -> Self {
        parse_test_value_str(contents).into()
    }
}

fn parse_test_value_str(contents: &str) -> Value {
    let reader = ion_rs_old::ReaderBuilder::new()
        .build(contents)
        .expect("reading contents");
    let mut iter = IonDecoderBuilder::new(
        IonDecoderConfig::default().with_mode(Encoding::PartiqlEncodedAsIon),
    )
    .build(reader)
    .expect("building decoder");

    let val = iter.next();

    val.expect("test value to exist")
        .expect("value decode to succeed")
}

#[cfg(test)]
#[cfg(not(feature = "conformance_test"))]
mod tests {
    use super::parse_test_value_str;

    use partiql_value::{bag, list, tuple, Value};

    #[track_caller]
    fn parse(test: &str, expected: Value) {
        let val = parse_test_value_str(test);
        assert_eq!(val, expected);
    }

    #[test]
    fn simple() {
        parse("null", Value::Null);
        parse("$missing::null", Value::Missing);
        parse("9", Value::Integer(9));
        parse("true", Value::Boolean(true));
        parse("false", Value::Boolean(false));
        parse("\"str\"", Value::String(Box::new("str".into())));
    }

    #[test]
    fn bag() {
        let test = "$bag::[
            {
                f: 1,
                d: 2e0,
                s: 1
            }
        ]";
        let expected = Value::from(bag![tuple![
            ("f", 1),
            ("d", Value::Real(2.0.into())),
            ("s", 1)
        ]]);
        parse(test, expected);
    }

    #[test]
    fn tuple() {
        parse(
            "{
                    sensor: 1,
                    reading: 42
                  }",
            Value::Tuple(Box::new(tuple![("sensor", 1), ("reading", 42)])),
        );
    }

    #[test]
    fn tt2() {
        parse(
            "{
                    sensors: [
                        {
                            sensor: 1
                        },
                        {
                            sensor: 2
                        }
                    ],
                    logs: [
                        {
                            sensor: 1,
                            co: 4d-1
                        },
                        {
                            sensor: 1,
                            co: 2d-1
                        },
                        {
                            sensor: 2,
                            co: 3d-1
                        }
                    ]
                }",
            Value::Tuple(Box::new(tuple![
                (
                    "sensors",
                    list![tuple![("sensor", 1)], tuple![("sensor", 2)]]
                ),
                (
                    "logs",
                    list![
                        tuple![("sensor", 1), ("co", rust_decimal::Decimal::new(4, 1))],
                        tuple![("sensor", 1), ("co", rust_decimal::Decimal::new(2, 1))],
                        tuple![("sensor", 2), ("co", rust_decimal::Decimal::new(3, 1))]
                    ]
                )
            ])),
        );
    }

    #[test]
    fn list() {
        let test = "[
            {
                f: 1,
                d: 2e0,
                s: 1
            }
        ]";
        let expected = Value::from(list![tuple![
            ("f", 1),
            ("d", Value::Real(2.0.into())),
            ("s", 1)
        ]]);
        parse(test, expected);
    }
}

/// The port of PLK 1.9.0's `ResultMatchTest`
/// (`test/partiql-tests-runner/src/test/kotlin/org/partiql/runner/util/ResultMatchTest.kt`),
/// through [`result_matches`]. The values are built by hand rather than read from `$json` Ion.
///
/// Not ported: `jsonInsideAMapValue` (PLR has no map value), `otherComparatorErrorsAreNotHidden`
/// (PLR's comparison can't fail), and `aQueryErrorIsRaisedOnceWhenTheResultIsCopied` and
/// `aNestedLazyValueIsReadOnce` (PLR results are already in memory).
#[cfg(test)]
#[cfg(not(feature = "conformance_test"))]
mod result_match_tests {
    use super::{result_matches, unordered_matches, TestValue};

    use partiql_value::json::{BuildError, JsonBuilder, JsonTime};
    use partiql_value::{bag, list, tuple, Value};
    use rust_decimal::Decimal;

    fn json(f: impl FnOnce(&mut JsonBuilder) -> Result<(), BuildError>) -> Value {
        let mut b = JsonBuilder::new();
        f(&mut b).expect("a valid item");
        Value::from(b.finish().expect("a complete item"))
    }

    fn int(v: i32) -> Value {
        json(|b| b.int(v))
    }

    fn object(members: &[(&str, i32)]) -> Value {
        json(|b| {
            b.begin_object()?;
            for (k, v) in members {
                b.key(k)?;
                b.int(*v)?;
            }
            b.end()
        })
    }

    fn array(elements: &[i32]) -> Value {
        json(|b| {
            b.begin_array()?;
            for v in elements {
                b.int(*v)?;
            }
            b.end()
        })
    }

    #[track_caller]
    fn matches(actual: Value, expected: Value) -> bool {
        let both = result_matches(&actual, &expected);
        assert_eq!(
            both,
            result_matches(&expected, &actual),
            "the match is not symmetric"
        );
        assert_eq!(both, TestValue::from(actual) == TestValue::from(expected));
        both
    }

    #[test]
    fn objects_match_in_any_order_and_count_repeats() {
        assert!(matches(
            object(&[("a", 1), ("b", 2)]),
            object(&[("b", 2), ("a", 1)])
        ));
        assert!(matches(
            object(&[("a", 1), ("a", 1)]),
            object(&[("a", 1), ("a", 1)])
        ));
        assert!(!matches(object(&[("a", 1), ("a", 1)]), object(&[("a", 1)])));
        assert!(!matches(object(&[("a", 1)]), object(&[("a", 1), ("a", 1)])));
    }

    #[test]
    fn arrays_match_in_order() {
        assert!(matches(array(&[1, 2]), array(&[1, 2])));
        assert!(!matches(array(&[1, 2]), array(&[2, 1])));
    }

    #[test]
    fn numbers_match_by_type_value_and_scale() {
        assert!(matches(int(7), int(7)));
        assert!(!matches(int(7), json(|b| b.decimal_i128(70, 1))));
        assert!(!matches(int(7), json(|b| b.bigint(3_000_000_000))));
        assert!(!matches(
            json(|b| b.decimal_i128(105, 1)),
            json(|b| b.decimal_i128(1050, 2))
        ));
        assert!(!matches(
            json(|b| b.double(1.0)),
            json(|b| b.decimal_i128(10, 1))
        ));
    }

    #[test]
    fn times_match_in_every_field_including_the_offset() {
        let time = JsonTime {
            hour: 2,
            minute: 30,
            second: 59,
            nanosecond: 0,
        };
        let t = |offset: Option<i16>| json(|b| b.time(time, offset));
        assert!(matches(t(Some(-480)), t(Some(-480))));
        assert!(!matches(t(Some(-480)), t(Some(0))));
        assert!(!matches(t(Some(0)), t(None)));
    }

    /// Without PLK's third assertion, which needs an SQL NULL of type JSON. PLR has none.
    #[test]
    fn nulls_match_only_their_own_kind() {
        assert!(!matches(json(|b| b.null()), Value::Null));
        assert!(!matches(Value::Null, json(|b| b.null())));
        assert!(matches(json(|b| b.null()), json(|b| b.null())));
    }

    #[test]
    fn missing_matches_only_missing() {
        assert!(matches(
            Value::from(bag![Value::Missing, int(1)]),
            Value::from(bag![int(1), Value::Missing])
        ));
        assert!(!matches(
            Value::from(bag![Value::Null, int(1)]),
            Value::from(bag![Value::Missing, int(1)])
        ));
    }

    #[test]
    fn a_json_value_never_matches_another_type() {
        assert!(!matches(Value::from(tuple![("a", 1)]), object(&[("a", 1)])));
        assert!(!matches(json(|b| b.string("x")), Value::from("x")));
    }

    #[test]
    fn a_result_with_json_does_not_match_an_expected_value_without() {
        assert!(!matches(int(1), Value::from(1)));
        assert!(!matches(Value::from(bag![int(1)]), Value::from(bag![1])));
    }

    /// `aStructMatchesARowWithTheSameFields`, with a tuple, since PLR has no ROW value.
    #[test]
    fn a_tuple_matches_a_tuple_with_the_same_fields() {
        let actual = Value::from(tuple![("a", int(1)), ("b", 2)]);
        assert!(matches(
            actual.clone(),
            Value::from(tuple![("b", 2), ("a", int(1))])
        ));
        assert!(!matches(
            actual,
            Value::from(tuple![("b", 3), ("a", int(1))])
        ));
    }

    #[test]
    fn containers_of_json_match_deeply() {
        let a1 = || Value::from(tuple![("a", array(&[1]))]);
        assert!(matches(
            Value::from(bag![a1(), 2]),
            Value::from(bag![2, a1()])
        ));
        assert!(!matches(
            Value::from(bag![a1()]),
            Value::from(bag![tuple![("a", array(&[2]))]])
        ));
        assert!(matches(
            Value::from(list![1, int(2)]),
            Value::from(list![1, int(2)])
        ));
    }

    /// PLK's comparator finds a DOUBLE equal to two BIGINTs near 2^53. Canonical equality is exact,
    /// so only 9007199254740992 matches `9007199254740992e0`, and both orders of the result match.
    #[test]
    fn bigints_near_2_pow_53_match_only_their_exact_double() {
        let row = |n: Value| Value::from(tuple![("j", int(1)), ("n", n)]);
        let expected = || {
            Value::from(bag![
                row(Value::from(9_007_199_254_740_992.0)),
                row(Value::from(9_007_199_254_740_993_i64))
            ])
        };
        let (n2, n3) = (
            || Value::from(9_007_199_254_740_992_i64),
            || Value::from(9_007_199_254_740_993_i64),
        );
        assert!(matches(Value::from(bag![row(n3()), row(n2())]), expected()));
        assert!(matches(Value::from(bag![row(n2()), row(n3())]), expected()));
        // A DOUBLE does not match a BIGINT it rounds from.
        assert!(!matches(
            Value::from(bag![row(n3()), row(n3())]),
            expected()
        ));
    }

    /// The case the multiset match exists for: a relation that is not an equivalence, where the
    /// first candidate of e[0] is the only candidate of e[1].
    #[test]
    fn kuhn_finds_a_perfect_matching_past_a_wrong_first_choice() {
        let pairs = [(0, 0), (0, 1), (1, 0), (2, 2)];
        let rel = |x: &usize, y: &usize| pairs.contains(&(*x, *y));
        assert!(unordered_matches(&[0, 1, 2], &[0, 1, 2], rel));
        // e[1] and e[2] both match only a[0].
        let rel = |x: &usize, y: &usize| *x == 0 || *y == 0;
        assert!(!unordered_matches(&[0, 1, 2], &[0, 1, 2], rel));
        assert!(!unordered_matches(&[0, 1], &[0], |_, _| true));
        assert!(unordered_matches::<usize>(&[], &[], |_, _| false));
    }

    /// e[j] matches the a that holds j + 1, tried first, and the a that holds j. Each e[j] takes
    /// j + 1 until the last, which finds j taken and moves every earlier match down by one, along
    /// one augmenting path through all n elements.
    #[test]
    fn kuhn_follows_a_long_augmenting_path() {
        // The search keeps its own stack, so a small thread stack is enough. A recursive one overflows it
        let run = std::thread::Builder::new().stack_size(128 * 1024);
        run.spawn(long_augmenting_path)
            .expect("a thread")
            .join()
            .expect("a match");
    }

    fn long_augmenting_path() {
        let n = 2_000;
        let a: Vec<usize> = (0..n).rev().collect();
        let e: Vec<usize> = (0..n).collect();
        let rel = |x: &usize, y: &usize| *x == *y || *x == *y + 1;
        assert!(unordered_matches(&a, &e, rel));
        let rel = |x: &usize, y: &usize| *x == *y + 1;
        assert!(!unordered_matches(&a, &e, rel));
    }

    /// Results with no JSON compare as before, including a nested MISSING against an expected NULL.
    #[test]
    fn results_without_json_compare_as_before() {
        assert!(matches(Value::Missing, Value::Null));
        assert!(matches(
            Value::from(bag![Value::Missing]),
            Value::from(bag![Value::Null])
        ));
        assert!(matches(Value::from(1), Value::from(1.0)));
        assert!(matches(Value::from(f64::NAN), Value::from(f64::NAN)));
        assert!(!matches(Value::from(1), Value::from(2)));
    }

    /// Inside a value that holds JSON, the other parts use canonical equality: NULL is not MISSING,
    /// NaN matches NaN, and numbers match by value across types.
    #[test]
    fn parts_without_json_use_canonical_equality() {
        let with = |v: Value| Value::from(tuple![("j", int(1)), ("v", v)]);
        assert!(!matches(with(Value::Missing), with(Value::Null)));
        assert!(matches(
            with(Value::from(f64::NAN)),
            with(Value::from(f64::NAN))
        ));
        assert!(matches(
            with(Value::from(1)),
            with(Value::from(Decimal::new(100, 2)))
        ));
        assert!(!matches(
            Value::from(list![Value::Missing, int(1)]),
            Value::from(list![Value::Null, int(1)])
        ));
        assert!(!matches(
            Value::from(list![int(1)]),
            Value::from(bag![int(1)])
        ));
        assert!(!matches(
            Value::from(tuple![("a", int(1))]),
            Value::from(tuple![("b", int(1))])
        ));
    }
}
