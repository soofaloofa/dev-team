//! Built-in deny rules for cloud and container tooling, evaluated on real argv by
//! `argv::builtin_rule`. Best-effort friction against an agent shell reaching cloud control
//! planes or escaping a container: the load-bearing controls are least-privilege credentials
//! and the sandbox. Read-only verbs (`describe-*`, `ls`, `ps`, `logs`) stay allowed.

/// Global options that consume the following word, per tool.
const DOCKER_VALUE_OPTS: &[&str] = &[
    "-H",
    "--host",
    "--context",
    "-c",
    "--config",
    "-l",
    "--log-level",
];
const AWS_VALUE_OPTS: &[&str] = &[
    "--profile",
    "--region",
    "--endpoint-url",
    "--output",
    "--query",
    "--color",
    "--ca-bundle",
    "--cli-read-timeout",
    "--cli-connect-timeout",
    "--cli-binary-format",
];

/// Operands (non-option words) with option values skipped; `--opt=value` forms are one word.
fn operands<'a>(args: &'a [String], value_opts: &[&str]) -> Vec<&'a str> {
    let mut out = Vec::new();
    let mut i = 0;
    while i < args.len() {
        let w = args[i].as_str();
        if w.starts_with('-') && w.len() > 1 {
            if value_opts.contains(&w) {
                i += 1;
            }
        } else {
            out.push(w);
        }
        i += 1;
    }
    out
}

pub fn rule(prog: &str, args: &[String]) -> Option<String> {
    match prog {
        "docker" | "podman" | "nerdctl" => docker_rule(prog, args),
        "aws" => aws_rule(args),
        "dev-team" => self_rule(args),
        _ => None,
    }
}

/// The agent must not drive remote hosts or rewrite the instance registry from its shell.
fn self_rule(args: &[String]) -> Option<String> {
    let ops = operands(args, &["--backend", "--model", "--approval", "--cwd"]);
    if ops.first() == Some(&"remote") {
        let verb = ops.get(1).copied().unwrap_or("");
        if !matches!(verb, "list" | "") {
            return Some(format!("dev-team remote {verb} is a human-only action"));
        }
    }
    None
}

fn docker_rule(prog: &str, args: &[String]) -> Option<String> {
    let ops = operands(args, DOCKER_VALUE_OPTS);
    let sub = *ops.first()?;
    let sub2 = ops.get(1).copied().unwrap_or("");
    // `docker container run`, `docker image prune`, ...
    let (group, verb) = if matches!(
        sub,
        "container" | "image" | "volume" | "network" | "system" | "builder" | "buildx"
    ) {
        (sub, sub2)
    } else {
        ("", sub)
    };
    if verb == "prune"
        || (group == "system" && verb == "prune")
        || (group == "volume" && verb == "rm")
    {
        return Some(format!("{prog} {sub} {verb} deletes container data"));
    }
    if verb == "push" {
        return Some(format!("{prog} push publishes an image"));
    }
    if !matches!(verb, "run" | "create" | "exec") {
        return None;
    }
    let mut it = args.iter().peekable();
    while let Some(w) = it.next() {
        let (flag, inline): (&str, Option<&str>) = match w.split_once('=') {
            Some((f, v)) if f.starts_with("--") => (f, Some(v)),
            _ => (w.as_str(), None),
        };
        let mut val = || {
            inline
                .map(String::from)
                .or_else(|| it.peek().map(|s| s.to_string()))
        };
        match flag {
            "--privileged" => {
                return Some(format!("{prog} --privileged disables container isolation"))
            }
            "--pid" | "--net" | "--network" | "--ipc" | "--uts" | "--userns" | "--cgroupns" => {
                if val().as_deref() == Some("host") {
                    return Some(format!("{prog} {flag}=host shares a host namespace"));
                }
            }
            "--cap-add" => {
                if let Some(v) = val() {
                    let v = v.to_ascii_uppercase();
                    if v == "ALL"
                        || v.contains("SYS_ADMIN")
                        || v.contains("SYS_PTRACE")
                        || v.contains("SYS_MODULE")
                    {
                        return Some(format!("{prog} --cap-add {v} grants host-level capability"));
                    }
                }
            }
            "--security-opt" => {
                if val().is_some_and(|v| v.contains("unconfined")) {
                    return Some(format!(
                        "{prog} --security-opt unconfined disables confinement"
                    ));
                }
            }
            "--device" => return Some(format!("{prog} --device exposes a host device")),
            "-v" | "--volume" | "--mount" => {
                if let Some(v) = val() {
                    if let Some(why) = mount_rule(&v) {
                        return Some(format!("{prog}: {why}"));
                    }
                }
            }
            _ => {
                // `-vSRC:DST` glued short form
                if let Some(v) = w
                    .strip_prefix("-v")
                    .filter(|v| !v.is_empty() && !v.starts_with('-'))
                {
                    if let Some(why) = mount_rule(v) {
                        return Some(format!("{prog}: {why}"));
                    }
                }
            }
        }
    }
    None
}

/// Deny reason for a bind-mount spec (`SRC:DST[:opts]` or `type=bind,source=...,target=...`).
fn mount_rule(spec: &str) -> Option<String> {
    let sources: Vec<&str> = if spec.contains("source=") || spec.contains("src=") {
        spec.split(',')
            .filter_map(|p| p.strip_prefix("source=").or_else(|| p.strip_prefix("src=")))
            .collect()
    } else {
        spec.split(':').take(1).collect()
    };
    for s in sources {
        if s.contains("docker.sock") || s.contains("podman.sock") || s.contains("containerd.sock") {
            return Some("mounting the container runtime socket gives host control".into());
        }
        let t = s.trim_end_matches('/');
        if t.is_empty() && s.starts_with('/') {
            return Some("mounting the host root".into());
        }
        const SENSITIVE: &[&str] = &[
            "/etc", "/root", "/var", "/usr", "/bin", "/sbin", "/boot", "/proc", "/sys", "/dev",
            "/lib",
        ];
        if SENSITIVE
            .iter()
            .any(|p| t == *p || t.starts_with(&format!("{p}/")))
        {
            return Some(format!("mounting host path `{s}`"));
        }
        if t == "~"
            || t.starts_with("~/")
            || t.contains("/.aws")
            || t.contains("/.ssh")
            || t.ends_with("/.dev-team")
        {
            return Some(format!("mounting credentials/home path `{s}`"));
        }
    }
    None
}

fn aws_rule(args: &[String]) -> Option<String> {
    let ops = operands(args, AWS_VALUE_OPTS);
    let svc = *ops.first()?;
    let op = ops.get(1).copied().unwrap_or("");
    let deny = |why: &str| Some(format!("aws {svc} {op}: {why}"));
    let has = |f: &str| args.iter().any(|a| a == f);
    // Any service: destructive verbs.
    if op.starts_with("delete-") || op.starts_with("terminate-") || op.starts_with("deregister-") {
        return deny("destructive cloud operation");
    }
    match (svc, op) {
        ("ec2", "run-instances" | "stop-instances" | "modify-instance-attribute")
        | ("ec2", "create-security-group")
        | (
            "cloudformation",
            "deploy" | "create-stack" | "update-stack" | "execute-change-set" | "create-change-set",
        )
        | ("secretsmanager", "get-secret-value")
        | ("ssm", "get-command-invocation" | "send-command" | "start-session")
        | ("kms", "decrypt")
        | ("lambda", "invoke") => deny("provisioning, secret read or remote execution"),
        ("ec2", o) if o.starts_with("authorize-security-group") => deny("changes network exposure"),
        ("ssm", "get-parameter" | "get-parameters" | "get-parameters-by-path")
            if has("--with-decryption") =>
        {
            deny("decrypts a secret parameter")
        }
        ("iam", o)
            if o.starts_with("create-")
                || o.starts_with("put-")
                || o.starts_with("attach-")
                || o.starts_with("detach-")
                || o.starts_with("update-")
                || matches!(o, "add-role-to-instance-profile" | "pass-role") =>
        {
            deny("IAM mutation")
        }
        ("s3", "rm" | "rb" | "mv" | "sync") => deny("writes or deletes bucket data"),
        ("s3", "cp") if ops.last().is_some_and(|d| d.starts_with("s3://")) => {
            deny("uploads to a bucket")
        }
        ("s3api", o)
            if o.starts_with("put-")
                || o.contains("multipart-upload")
                || matches!(o, "copy-object" | "restore-object") =>
        {
            deny("writes bucket data")
        }
        _ => None,
    }
}

#[cfg(test)]
mod tests {
    use crate::argv::builtin_deny as d;

    #[test]
    fn docker_isolation_escapes_denied() {
        for c in [
            "docker run --privileged alpine",
            "docker run --pid=host alpine",
            "docker run --network host alpine",
            "docker run -v /var/run/docker.sock:/var/run/docker.sock alpine",
            "docker run --volume=/:/host alpine",
            "docker run -v /etc:/e:ro alpine",
            "docker run --mount type=bind,source=/root,target=/r alpine",
            "docker run -v ~/.aws:/root/.aws alpine",
            "docker run --cap-add SYS_ADMIN alpine",
            "docker run --cap-add=ALL alpine",
            "docker run --security-opt seccomp=unconfined alpine",
            "docker run --device /dev/sda alpine",
            "docker -H tcp://x:2375 run --privileged a",
            "docker container run --privileged a",
            "podman run --privileged a",
            "docker system prune -af",
            "docker volume rm v",
            "docker push img",
            "sudo docker exec --privileged c sh",
        ] {
            assert!(d(c).is_some(), "should deny: {c}");
        }
    }

    #[test]
    fn docker_normal_use_allowed() {
        for c in [
            "docker ps",
            "docker build -t x .",
            "docker run --rm -v ./src:/src alpine ls",
            "docker run -v data:/data alpine",
            "docker run --cap-add NET_BIND_SERVICE alpine",
            "docker run --network mynet alpine",
            "docker logs c",
            "echo docker run --privileged",
        ] {
            assert!(d(c).is_none(), "should allow: {c}");
        }
    }

    #[test]
    fn aws_mutations_denied_reads_allowed() {
        for c in [
            "aws ec2 terminate-instances --instance-ids i-1",
            "aws --profile p ec2 terminate-instances --instance-ids i-1",
            "aws ec2 --region r terminate-instances",
            "aws cloudformation delete-stack --stack-name x",
            "aws cloudformation deploy --template-file t",
            "aws ec2 run-instances --image-id a",
            "aws ec2 authorize-security-group-ingress --group-id g",
            "aws iam create-role --role-name r",
            "aws iam attach-role-policy --role-name r",
            "aws s3 rm s3://b/k",
            "aws s3 cp f s3://b/k",
            "aws s3api put-object --bucket b",
            "aws s3api create-multipart-upload --bucket b",
            "aws secretsmanager get-secret-value --secret-id s",
            "aws ssm get-parameter --name n --with-decryption",
            "aws ssm get-command-invocation --command-id c",
            "aws lambda delete-function --function-name f",
        ] {
            assert!(d(c).is_some(), "should deny: {c}");
        }
        for c in [
            "aws ec2 describe-instances",
            "aws --profile p s3 ls",
            "aws s3 cp s3://b/k ./k",
            "aws sts get-caller-identity",
            "aws ssm get-parameter --name n",
            "aws cloudformation describe-stacks",
        ] {
            assert!(d(c).is_none(), "should allow: {c}");
        }
    }

    #[test]
    fn remote_verbs_are_human_only() {
        assert!(d("dev-team remote exec box -- ls").is_some());
        assert!(d("dev-team remote add b h").is_some());
        assert!(d("dev-team --cwd /x remote tunnel b").is_some());
        assert!(d("dev-team remote list").is_none());
        assert!(d("dev-team run hello").is_none());
    }
}
