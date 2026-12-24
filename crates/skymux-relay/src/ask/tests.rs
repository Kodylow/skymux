use super::*;

#[test]
fn nobody_spends_more_than_their_share_of_a_day() {
    let mut today = Today::default();
    let mut ask = |day, person, limited| today.count(day, person, limited, 8);
    assert_eq!([ask(1, "a", true), ask(1, "a", true)], [Ok(()), Ok(())]);
    assert_eq!(ask(1, "a", true), Err(TOO_MANY_OF_YOURS));
    assert_eq!(ask(1, "b", true), Ok(()));
    for _ in 0..5 {
        assert_eq!(ask(1, "operator", false), Ok(()));
    }
    assert_eq!(ask(1, "operator", false), Err(TOO_MANY));
    assert_eq!(ask(2, "a", true), Ok(()), "a new day");
}
