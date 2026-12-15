use serde::Serialize;

#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize)]
pub(super) struct CiEnvironment {
    #[serde(skip_serializing_if = "Option::is_none")]
    run_id: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    run_url: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    run_attempt: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    job_id: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    job_key: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    job_name: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    job_url: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    job_attempt: Option<String>,
}

pub(super) fn detect(name: &str, get: impl Fn(&str) -> Option<String>) -> Option<CiEnvironment> {
    let mut ci = CiEnvironment::default();
    match name {
        "github_actions" => {
            ci.run_id = get("GITHUB_RUN_ID");
            ci.run_attempt = attempt(get("GITHUB_RUN_ATTEMPT"), false);
            ci.job_key = get("GITHUB_JOB");
            if let (Some(server), Some(repository), Some(run_id)) = (
                get("GITHUB_SERVER_URL"),
                get("GITHUB_REPOSITORY"),
                ci.run_id.as_ref(),
            ) {
                ci.run_url = Some(format!(
                    "{}/{repository}/actions/runs/{run_id}",
                    server.trim_end_matches('/')
                ));
            }
        }
        "gitlab_ci" => {
            ci.run_id = get("CI_PIPELINE_ID");
            ci.run_url = get("CI_PIPELINE_URL");
            ci.job_id = get("CI_JOB_ID");
            ci.job_name = get("CI_JOB_NAME");
            ci.job_url = get("CI_JOB_URL");
            ci.job_attempt = attempt(get("CI_JOB_RETRY_COUNT"), true);
        }
        "circleci" => {
            ci.run_id = get("CIRCLE_WORKFLOW_ID");
            ci.job_id = get("CIRCLE_WORKFLOW_JOB_ID");
            ci.job_name = get("CIRCLE_JOB");
            ci.job_url = get("CIRCLE_BUILD_URL");
        }
        "buildkite" => {
            ci.run_id = get("BUILDKITE_BUILD_ID");
            ci.run_url = get("BUILDKITE_BUILD_URL");
            ci.job_id = get("BUILDKITE_JOB_ID");
            ci.job_name = get("BUILDKITE_LABEL");
            ci.job_attempt = attempt(get("BUILDKITE_RETRY_COUNT"), true);
        }
        "jenkins" => {
            ci.run_id = get("BUILD_ID");
            ci.run_url = get("BUILD_URL");
            ci.job_key = get("JOB_NAME");
        }
        "azure_pipelines" => {
            ci.run_id = get("BUILD_BUILDID");
            ci.job_id = get("SYSTEM_JOBID");
            ci.job_key = get("SYSTEM_JOBNAME");
            ci.job_name = get("SYSTEM_JOBDISPLAYNAME");
            ci.job_attempt = attempt(get("SYSTEM_JOBATTEMPT"), false);
        }
        "teamcity" => {
            ci.run_id = get("BUILD_NUMBER");
            ci.run_url = get("BUILD_URL");
        }
        "travis" => {
            ci.run_id = get("TRAVIS_BUILD_ID");
            ci.run_url = get("TRAVIS_BUILD_WEB_URL");
            ci.job_id = get("TRAVIS_JOB_ID");
            ci.job_name = get("TRAVIS_JOB_NAME");
            ci.job_url = get("TRAVIS_JOB_WEB_URL");
        }
        "bitbucket" => {
            ci.run_id = get("BITBUCKET_PIPELINE_UUID");
            ci.job_id = get("BITBUCKET_STEP_UUID");
            ci.job_attempt = attempt(get("BITBUCKET_STEP_RUN_NUMBER"), false);
        }
        _ => {}
    }
    (ci != CiEnvironment::default()).then_some(ci)
}

fn attempt(value: Option<String>, is_retry_count: bool) -> Option<String> {
    let number = value?.parse::<u64>().ok()?;
    let number = if is_retry_count {
        number.checked_add(1)?
    } else {
        number
    };
    (number > 0).then(|| number.to_string())
}

#[cfg(test)]
mod tests {
    use super::detect;
    use serde_json::json;
    use std::collections::HashMap;

    #[test]
    fn provider_fields_follow_the_spec() {
        let cases = [
            (
                "gitlab_ci",
                vec![
                    ("CI_PIPELINE_ID", "p"),
                    ("CI_PIPELINE_URL", "pu"),
                    ("CI_JOB_ID", "j"),
                    ("CI_JOB_NAME", "name"),
                    ("CI_JOB_URL", "ju"),
                    ("CI_JOB_RETRY_COUNT", "2"),
                ],
                json!({"run_id":"p", "run_url":"pu", "job_id":"j", "job_name":"name", "job_url":"ju", "job_attempt":"3"}),
            ),
            (
                "circleci",
                vec![
                    ("CIRCLE_WORKFLOW_ID", "p"),
                    ("CIRCLE_WORKFLOW_JOB_ID", "j"),
                    ("CIRCLE_JOB", "name"),
                    ("CIRCLE_BUILD_URL", "ju"),
                ],
                json!({"run_id":"p", "job_id":"j", "job_name":"name", "job_url":"ju"}),
            ),
            (
                "buildkite",
                vec![
                    ("BUILDKITE_BUILD_ID", "p"),
                    ("BUILDKITE_BUILD_URL", "pu"),
                    ("BUILDKITE_JOB_ID", "j"),
                    ("BUILDKITE_LABEL", "name"),
                    ("BUILDKITE_RETRY_COUNT", "0"),
                ],
                json!({"run_id":"p", "run_url":"pu", "job_id":"j", "job_name":"name", "job_attempt":"1"}),
            ),
            (
                "jenkins",
                vec![("BUILD_ID", "p"), ("BUILD_URL", "pu"), ("JOB_NAME", "key")],
                json!({"run_id":"p", "run_url":"pu", "job_key":"key"}),
            ),
            (
                "azure_pipelines",
                vec![
                    ("BUILD_BUILDID", "p"),
                    ("SYSTEM_JOBID", "j"),
                    ("SYSTEM_JOBNAME", "key"),
                    ("SYSTEM_JOBDISPLAYNAME", "name"),
                    ("SYSTEM_JOBATTEMPT", "2"),
                ],
                json!({"run_id":"p", "job_id":"j", "job_key":"key", "job_name":"name", "job_attempt":"2"}),
            ),
            (
                "teamcity",
                vec![("BUILD_NUMBER", "p"), ("BUILD_URL", "pu")],
                json!({"run_id":"p", "run_url":"pu"}),
            ),
            (
                "travis",
                vec![
                    ("TRAVIS_BUILD_ID", "p"),
                    ("TRAVIS_BUILD_WEB_URL", "pu"),
                    ("TRAVIS_JOB_ID", "j"),
                    ("TRAVIS_JOB_NAME", "name"),
                    ("TRAVIS_JOB_WEB_URL", "ju"),
                ],
                json!({"run_id":"p", "run_url":"pu", "job_id":"j", "job_name":"name", "job_url":"ju"}),
            ),
            (
                "bitbucket",
                vec![
                    ("BITBUCKET_PIPELINE_UUID", "p"),
                    ("BITBUCKET_STEP_UUID", "j"),
                    ("BITBUCKET_STEP_RUN_NUMBER", "2"),
                ],
                json!({"run_id":"p", "job_id":"j", "job_attempt":"2"}),
            ),
        ];
        for (provider, vars, expected) in cases {
            let vars: HashMap<_, _> = vars.into_iter().collect();
            let actual = detect(provider, |key| vars.get(key).map(|v| (*v).to_owned()));
            assert_eq!(
                serde_json::to_value(actual).unwrap(),
                expected,
                "{provider}"
            );
        }
    }

    #[test]
    fn missing_url_parts_and_invalid_attempts_are_omitted() {
        let vars = HashMap::from([
            ("GITHUB_RUN_ID", "42"),
            ("GITHUB_RUN_ATTEMPT", "0"),
            ("GITHUB_REPOSITORY", "org/repo"),
        ]);
        let github = detect("github_actions", |key| {
            vars.get(key).map(|v| (*v).to_owned())
        });
        assert_eq!(
            serde_json::to_value(github).unwrap(),
            json!({"run_id":"42"})
        );
        assert!(detect("ci", |_| Some("unrelated".into())).is_none());
        for invalid in ["-1", "invalid", "18446744073709551615"] {
            assert!(detect("buildkite", |key| (key == "BUILDKITE_RETRY_COUNT")
                .then(|| invalid.to_owned()))
            .is_none());
        }
    }
}
