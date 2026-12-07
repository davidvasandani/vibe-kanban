use git::GitService;
use git2::Repository;
use tempfile::tempdir;

#[test]
fn selects_one_free_name_without_changing_occupied_refs() {
    let git = GitService::new();
    let first = tempdir().unwrap();
    let second = tempdir().unwrap();
    let paths = [first.path().to_owned(), second.path().to_owned()];
    for path in &paths {
        git.initialize_repo_with_main_branch(path).unwrap();
    }
    let select = || {
        git.available_workspace_branch(&paths, "vk/task", "unique")
            .unwrap()
    };
    assert_eq!(select(), "vk/task");
    git.create_branch(second.path(), "vk/task", "main").unwrap();
    assert_eq!(select(), "vk/task-unique-1");
    git.create_branch(first.path(), "vk/task-unique-1", "main")
        .unwrap();
    assert_eq!(select(), "vk/task-unique-2");
    for (dir, occupied) in [
        (first.path(), "vk/task-unique-1"),
        (second.path(), "vk/task"),
    ] {
        let repo = Repository::open(dir).unwrap();
        assert_eq!(
            repo.refname_to_id(&format!("refs/heads/{occupied}"))
                .unwrap(),
            repo.refname_to_id("refs/heads/main").unwrap()
        );
        assert!(!git.local_branch_exists(dir, "vk/task-unique-2").unwrap());
    }
}

#[test]
fn invalid_repository_is_an_error() {
    let dir = tempdir().unwrap();
    assert!(
        GitService::new()
            .available_workspace_branch(&[dir.path().to_owned()], "vk/task", "unique")
            .is_err()
    );
}

#[test]
fn chooses_a_creatable_name_for_parent_and_child_ref_conflicts() {
    for occupied in ["vk", "vk/task/topic"] {
        let dir = tempdir().unwrap();
        let git = GitService::new();
        git.initialize_repo_with_main_branch(dir.path()).unwrap();
        git.create_branch(dir.path(), occupied, "main").unwrap();
        let selected = git
            .available_workspace_branch(&[dir.path().to_owned()], "vk/task", "unique")
            .unwrap();
        git.create_branch(dir.path(), &selected, "main").unwrap();
        assert!(git.local_branch_exists(dir.path(), occupied).unwrap());
    }
}
