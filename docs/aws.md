# Amazon EC2

Crosstown can rent one Amazon EC2 Linux instance for each job through EC2's own API, with your AWS access key. The driver is built into Crosstown, so there is no adapter to install. Each instance runs on your own AWS account.

This is separate from the **Amazon EC2** SSH card, which uses an instance you already run. That card is unchanged. See [Connections](connections.md#cloud-hosts).

## How an instance ends

Every instance has two guards that end it at the job's expiry, even if Crosstown, this computer or the network has gone.

1. **AWS ends it.** Right after the launch, Crosstown creates a one-time [EventBridge Scheduler](https://docs.aws.amazon.com/scheduler/latest/UserGuide/schedule-types.html) schedule. At the job's expiry it calls `TerminateInstances` for that one instance. The schedule is named after the job's claim, lives in the `crosstown` schedule group and deletes itself after it runs. Scheduler runs a schedule within the minute it names. AWS enforces this guard.
2. **The machine ends itself.** Crosstown launches the instance with its shutdown behaviour set to *terminate*. At every boot, root sets a timer that powers the machine off at the expiry. A power-off then terminates the instance. The job's user has no sudo, so it can't cancel the timer. **This guard is enforced by the machine, not by AWS.** It works only while the image runs cloud-init and systemd and its clock is right.

An instance never runs without the first guard. If Crosstown can't create the schedule, it terminates the instance straight away and the job fails before any code is sent.

## Set up your AWS account

You need:

- an IAM user or role whose access key Crosstown uses, with the policy below
- an IAM role that EventBridge Scheduler assumes to terminate instances
- a default VPC in each region you list, whose default subnets give instances a public IPv4 address

The examples use the account label `team` and the AWS account `123456789012`. Replace both.

### The scheduler role

Create a role named, for example, `crosstown-scheduler`. Its trust policy lets only Scheduler, acting for schedules in your `crosstown` group, assume it:

```json
{
  "Version": "2012-10-17",
  "Statement": [{
    "Effect": "Allow",
    "Principal": {"Service": "scheduler.amazonaws.com"},
    "Action": "sts:AssumeRole",
    "Condition": {
      "StringEquals": {"aws:SourceAccount": "123456789012"},
      "ArnLike": {"aws:SourceArn": "arn:aws:scheduler:*:123456789012:schedule-group/crosstown"}
    }
  }]
}
```

Its only permission is to terminate instances that carry your Crosstown account tag:

```json
{
  "Version": "2012-10-17",
  "Statement": [{
    "Effect": "Allow",
    "Action": "ec2:TerminateInstances",
    "Resource": "arn:aws:ec2:*:123456789012:instance/*",
    "Condition": {"StringEquals": {"aws:ResourceTag/crosstown:account": "team"}}
  }]
}
```

### The policy for Crosstown's key

```json
{
  "Version": "2012-10-17",
  "Statement": [
    {"Sid": "Read", "Effect": "Allow",
     "Action": ["ec2:DescribeInstances", "ec2:DescribeSecurityGroups", "scheduler:ListSchedules"],
     "Resource": "*"},
    {"Sid": "LaunchFrom", "Effect": "Allow", "Action": "ec2:RunInstances",
     "Resource": ["arn:aws:ec2:*::image/*", "arn:aws:ec2:*:123456789012:subnet/*",
                  "arn:aws:ec2:*:123456789012:network-interface/*", "arn:aws:ec2:*:123456789012:security-group/*"]},
    {"Sid": "LaunchTagged", "Effect": "Allow", "Action": "ec2:RunInstances",
     "Resource": ["arn:aws:ec2:*:123456789012:instance/*", "arn:aws:ec2:*:123456789012:volume/*"],
     "Condition": {"StringEquals": {"aws:RequestTag/crosstown:account": "team"}}},
    {"Sid": "TagAtCreation", "Effect": "Allow", "Action": "ec2:CreateTags",
     "Resource": ["arn:aws:ec2:*:123456789012:instance/*", "arn:aws:ec2:*:123456789012:volume/*",
                  "arn:aws:ec2:*:123456789012:security-group/*"],
     "Condition": {"StringEquals": {"ec2:CreateAction": ["RunInstances", "CreateSecurityGroup"]}}},
    {"Sid": "Terminate", "Effect": "Allow", "Action": "ec2:TerminateInstances",
     "Resource": "arn:aws:ec2:*:123456789012:instance/*",
     "Condition": {"StringEquals": {"aws:ResourceTag/crosstown:account": "team"}}},
    {"Sid": "Group", "Effect": "Allow", "Action": "ec2:CreateSecurityGroup",
     "Resource": ["arn:aws:ec2:*:123456789012:security-group/*", "arn:aws:ec2:*:123456789012:vpc/*"]},
    {"Sid": "OpenSsh", "Effect": "Allow", "Action": "ec2:AuthorizeSecurityGroupIngress",
     "Resource": "arn:aws:ec2:*:123456789012:security-group/*",
     "Condition": {"StringEquals": {"aws:ResourceTag/crosstown:account": "team"}}},
    {"Sid": "Ubuntu", "Effect": "Allow", "Action": "ssm:GetParameter",
     "Resource": "arn:aws:ssm:*::parameter/aws/service/canonical/ubuntu/server/*"},
    {"Sid": "Schedules", "Effect": "Allow",
     "Action": ["scheduler:CreateSchedule", "scheduler:GetSchedule", "scheduler:DeleteSchedule"],
     "Resource": "arn:aws:scheduler:*:123456789012:schedule/crosstown/*"},
    {"Sid": "ScheduleGroup", "Effect": "Allow",
     "Action": ["scheduler:GetScheduleGroup", "scheduler:CreateScheduleGroup"],
     "Resource": "arn:aws:scheduler:*:123456789012:schedule-group/crosstown"},
    {"Sid": "PassSchedulerRole", "Effect": "Allow", "Action": "iam:PassRole",
     "Resource": "arn:aws:iam::123456789012:role/crosstown-scheduler",
     "Condition": {"StringEquals": {"iam:PassedToService": "scheduler.amazonaws.com"}}}
  ]
}
```

The key can only end instances tagged with your account, and only launch instances that carry that tag. It can't read user data, attach an instance profile or change other security groups. Leave out the `Ubuntu` statement if every offer pins an `ami`.

## Connect

```sh
xt connect ec2 --name builds --set account=team \
  --set 'offer=region=us-east-1,type=c7g.large,arch=arm64|region=us-west-2,type=c7g.large,arch=arm64' \
  --set scheduler_role=arn:aws:iam::123456789012:role/crosstown-scheduler \
  --set included_minutes=120 --set max_job_minutes=20 --set minute_rate=1 --dry-run
printf '%s:%s' "$KEY_ID" "$SECRET" | xt login aws-builds --token-stdin
```

Omit `--dry-run` to save. The account is a label of your choice. It marks your instances, volumes and security groups. Use one per AWS account.

An offer names a region, an instance type and its architecture, `x86_64` or `arm64` (Graviton). Crosstown tries offers in order. Add `ami=ami-…` to an offer to pin an image. Otherwise Crosstown uses Canonical's current Ubuntu LTS for the architecture, read from the public parameter `/aws/service/canonical/ubuntu/server/26.04/stable/current/ARCH/hvm/ebs-gp3/ami-id` in that region. An image must run cloud-init and systemd. Only commercial AWS regions are supported. EC2 Mac, Spot and the China and GovCloud partitions aren't.

Crosstown doesn't read AWS prices. Set `minute_rate` yourself: the included minutes one instance minute uses. One rate covers every offer of a target, so set it for the dearest one, or give differently priced types their own targets.

### Credentials

Crosstown looks for an access key in this order:

1. **A stored sign-in.** `xt login aws-NAME --token-stdin` takes `ACCESS_KEY_ID:SECRET_ACCESS_KEY`, or `ACCESS_KEY_ID:SECRET_ACCESS_KEY:SESSION_TOKEN` for temporary keys, on standard input. When a connection has a stored sign-in, Crosstown uses only that.
2. **The environment.** `AWS_ACCESS_KEY_ID`, `AWS_SECRET_ACCESS_KEY` and, for temporary keys, `AWS_SESSION_TOKEN`.
3. **A named profile.** Choose `auth=profile` and name it. Crosstown reads static keys for that profile from `~/.aws/credentials`, or from `AWS_SHARED_CREDENTIALS_FILE` if set.

IAM Identity Center (SSO), `credential_process` and role profiles aren't read yet. Crosstown refuses a profile that uses them.

The key signs each request in the `xt` process with [Signature Version 4](https://docs.aws.amazon.com/IAM/latest/UserGuide/reference_sigv-create-signed-request.html). It is never sent itself. It never goes to the SSH client, the instance, the job, a record or an error message. The SSH client runs without the three AWS variables. A rejected key names the `xt login` command or variables to check, never the key.

### Included minutes only

Until a live trial has been recorded, an EC2 instance runs only on included minutes, as with any external machine. There is no way around this. `--paid always` can't override it.

## What happens during a job

1. Crosstown records its intent. It makes sure the `crosstown` schedule group and your account's security group exist, and finds the image.
2. It launches one instance with `RunInstances`. The claim's name is the request's `ClientToken` and the instance's `Name` tag. The instance and its volume are tagged with the job (`crosstown:lease`), your account (`crosstown:account`) and the expiry (`crosstown:expires-at`). The request asks for IMDSv2 and for termination on shutdown. It is sent once.
3. It creates the expiry schedule. The schedule's description names the account, job and instance. Scheduler can tag only schedule groups, not schedules.
4. It waits for the instance to run, checks the expiry schedule is still there, then connects as `crosstown` on port 22 at the public IPv4 address.
5. The job runs over SSH.
6. Crosstown terminates the instance, deletes the schedule, and waits until EC2 shows the instance as terminated and Scheduler no longer has the schedule. Only then is it gone.

### SSH without key pairs

Crosstown makes two keys for each job: a login key and an ed25519 host key. The launch's user data gives the instance both. cloud-init installs the login key for a `crosstown` user with no password and no sudo, and the host key for sshd, with no other host keys. Crosstown pins that host key. A machine that presents any other key stops the job before any code is sent, and Crosstown terminates it. Neither key leaves this computer except in the launch request. Crosstown deletes its copies when the job ends.

User data is not secret. Anyone whose IAM permissions include `ec2:DescribeInstanceAttribute` on the instance can read the host key's private half, and so can root on the instance. At every boot, root blocks the instance metadata service for every other user, so the job can't read it there. The pin protects against anyone on the network between you and AWS. It doesn't protect against someone who can read your AWS account.

### Network

Crosstown uses one security group per account and region, `crosstown-ACCOUNT`, in the default VPC. It creates the group with your account tag on first use. It asks `https://checkip.amazonaws.com` for this computer's public IPv4 address and allows TCP 22 from that address only. It never removes rules and never opens port 22 to everyone. A group that already admits 40 addresses is full: remove old ones.

If Crosstown can't learn the address, for example behind IPv6-only or a proxy, it uses the group's existing SSH rules. If there are none, it refuses before launching and tells you which group needs a rule.

### The charge

EC2 bills Linux instances per second with a one-minute minimum while they run. Crosstown counts from the instance's launch time to the time EC2 gives for the start of its termination, with a 60-second minimum. If either time is missing or unreadable, it charges the whole reservation. A charge up to five minutes past the reservation counts as the reservation, since Scheduler runs within a minute of its time. More than that stops settlement until you check.

### Refusals

| EC2 answer | What Crosstown does |
| --- | --- |
| `InsufficientInstanceCapacity`, `Unsupported` | Tries the next offer. Leaves this offer alone for a minute, or an hour for `Unsupported`. |
| `InstanceLimitExceeded`, `VcpuLimitExceeded` | Tries the next offer. Leaves this offer alone for ten minutes. |
| `RequestLimitExceeded` | Tries the next offer. Leaves this offer alone for a minute. |
| Any other client error, such as `AuthFailure` or `UnauthorizedOperation` | Fails the job at no cost and says what to fix. |
| A server error or no answer | Treats the instance as possibly launched. Recovery finds it. |

EC2 launches nothing when it answers `RunInstances` with an error, so a refusal costs nothing. While an offer cools down, a group sends work to its other targets.

## Costs

AWS bills your account for the instance's running time, its EBS volume until it is deleted with the instance, the public IPv4 address while it is attached, and data transfer. Scheduler invocations are billed as well. Check [On-Demand pricing](https://aws.amazon.com/ec2/pricing/on-demand/) for your types and regions. Crosstown counts minutes against the allowance you enter. It can't see your AWS bill. Keep AWS Budgets or another spending alarm in place.

## Recovery

A job whose launch reply was lost keeps its slot. `xt reconcile RUN` finds the instance by its `ClientToken` and tags. If it has no expiry schedule, Crosstown adds one. `xt cancel RUN` terminates it. Crosstown never sends `RunInstances` twice, and the `ClientToken` makes any repeat return the same instance. So once EC2 has had 15 minutes past the job's expiry to show an instance, an instance it doesn't show was never launched or has been terminated. Crosstown then charges the whole reservation.

A terminated instance whose schedule is still there, for example because `xt` stopped in between, is settled by `xt reconcile RUN`. It deletes the schedule first.

A termination that EC2 hasn't finished stays open. `xt reconcile RUN` checks it again. `xt cancel RUN` asks again, which is safe.

`xt sweep NAME` lists your account's instances by tag and the schedules in the `crosstown` group, in every region the target's offers name. It terminates the instance of any job whose `xt` process has gone. It reports other instances and schedules with Crosstown names and your account, but doesn't touch them. Crosstown has no proof it owns them. Check those yourself in the EC2 and Scheduler consoles.

## Limits

- An EC2 instance can't be in a [warm pool](warm-pools.md) or use the [rental watchdog](rental-watchdog.md).
- The login is always `crosstown` and the default directory is `/home/crosstown/work`.
- The instance has no IAM instance profile, so the job has no AWS credentials of its own.

## AWS terms

Instances run on your own AWS account, under your agreement with AWS: the [AWS Customer Agreement](https://aws.amazon.com/agreement/) and the [Acceptable Use Policy](https://aws.amazon.com/aup/). Check that your workloads are allowed. Each member uses their own key on their own account. Crosstown never shares a key, an account or a console login, and it doesn't resell capacity.

## What is still unverified

The [fixture](../tests/aws.rs) runs every step above against a fake of EC2, SSM and Scheduler on this machine. It checks each request's signature. It doesn't contact AWS. A live trial must confirm these points:

- that Scheduler accepts the schedule as sent, assumes the role and terminates the instance within the minute
- the text of `StateTransitionReason` after a termination, which AWS doesn't document
- that Canonical publishes the Ubuntu 26.04 parameters above in each region
- that cloud-init on that image installs the supplied host key and no other, and that `iptables` is present for the metadata block
- how long EC2 takes to show an instance after launch and to finish a termination, and that the charge matches the bill
