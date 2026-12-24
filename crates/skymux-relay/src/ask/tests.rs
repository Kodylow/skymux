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

#[test]
fn one_person_leaves_room_for_others() {
    let mut desk = Desk::default();
    let first = desk.places_of("a", true);
    assert_eq!(first.available_permits(), PARALLEL_PER_PERSON);
    let job = Job {
        person: "a".to_string(),
        reply: watch::channel(None).1,
        forgotten: Arc::default(),
        places: first.clone(),
    };
    desk.jobs.insert([0; 16], job);
    assert!(Arc::ptr_eq(&first, &desk.places_of("a", true)));
    assert!(!Arc::ptr_eq(&first, &desk.places_of("b", true)));
}
