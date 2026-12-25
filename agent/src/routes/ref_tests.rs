use super::check_ref;

#[test]
fn a_name_that_is_another_directory_is_refused() {
	for bad in ["", ".", "..", "a/b", "../x"] {
		assert!(check_ref(bad).is_err(), "{bad:?} was accepted");
	}
	for good in ["app-7", "stack-7-db", "podkit-db-1.old"] {
		assert!(check_ref(good).is_ok(), "{good:?} was refused");
	}
}
