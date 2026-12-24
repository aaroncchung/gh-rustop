//! Reading, reviewing and changing one pull request (F7).

use serde::{Deserialize, Serialize};
use serde_json::{Value, json};

use crate::{ApiError, GitHub, PrStatus, Result, incomplete, net, pr_status};

/// 1,000 comments, reviews and threads each. Past this the oldest are kept
/// and [`PrDetail::truncated`] is set.
const MAX_DETAIL_PAGES: usize = 10;
/// 500 labels and people to pick from.
const MAX_CHOICE_PAGES: usize = 5;

const DETAIL_QUERY: &str = r#"
query($owner: String!, $name: String!, $number: Int!, $comments: String, $reviews: String, $reviewThreads: String) {
  repository(owner: $owner, name: $name) {
    viewerPermission mergeCommitAllowed squashMergeAllowed rebaseMergeAllowed viewerDefaultMergeMethod deleteBranchOnMerge
    pullRequest(number: $number) {
      id number title body url state isDraft createdAt
      author { login }
      baseRefName baseRefOid headRefName headRefOid isCrossRepository
      mergeable mergeStateStatus isMergeQueueEnabled reviewDecision
      viewerCanUpdate viewerDidAuthor
      labels(first: 100) { nodes { id name color } }
      reviewRequests(first: 100) { nodes { requestedReviewer {
        __typename ... on User { login } ... on Bot { login } ... on Mannequin { login } ... on Team { slug }
      } } }
      comments(first: 100, after: $comments) {
        pageInfo { hasNextPage endCursor }
        nodes { author { login } body createdAt url }
      }
      reviews(first: 100, after: $reviews) {
        pageInfo { hasNextPage endCursor }
        nodes { author { login } body state submittedAt url }
      }
      reviewThreads(first: 100, after: $reviewThreads) {
        pageInfo { hasNextPage endCursor }
        nodes {
          id isResolved isOutdated path line startLine originalLine diffSide subjectType viewerCanResolve viewerCanUnresolve viewerCanReply
          comments(first: 100) {
            pageInfo { hasNextPage }
            nodes { fullDatabaseId author { login } body createdAt url state diffHunk }
          }
        }
      }
    }
  }
}"#;

const CHOICES_QUERY: &str = r#"
query($owner: String!, $name: String!, $labels: String, $assignableUsers: String) {
  repository(owner: $owner, name: $name) {
    labels(first: 100, after: $labels, orderBy: {field: NAME, direction: ASC}) { pageInfo { hasNextPage endCursor } nodes { id name color } }
    assignableUsers(first: 100, after: $assignableUsers) { pageInfo { hasNextPage endCursor } nodes { login } }
  }
}"#;

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PrDetail {
    /// GraphQL node ID, for the mutations.
    pub id: String,
    pub number: u64,
    pub title: String,
    pub body: String,
    pub url: String,
    pub status: PrStatus,
    pub is_draft: bool,
    pub author: Option<String>,
    pub created_at: String,
    pub base_ref: String,
    pub base_oid: String,
    pub head_ref: String,
    pub head_oid: String,
    pub is_cross_repository: bool,
    /// Whether the branches merge cleanly; `None` while GitHub works it out.
    pub mergeable: Option<bool>,
    pub merge_state: MergeState,
    /// Merging goes through GitHub's merge queue.
    pub merge_queue: bool,
    /// APPROVED, CHANGES_REQUESTED, REVIEW_REQUIRED or None.
    pub review_decision: Option<String>,
    /// The user may change the title, description and state.
    pub can_update: bool,
    /// The user opened it, so can't approve or request changes.
    pub is_author: bool,
    /// The user may set labels and reviewers.
    pub can_triage: bool,
    /// The user may merge.
    pub can_push: bool,
    /// What the repository allows, the user's default first.
    pub merge_methods: Vec<MergeMethod>,
    /// GitHub deletes the head branch itself after a merge.
    pub deletes_branch: bool,
    pub labels: Vec<Label>,
    pub reviewers: Vec<Reviewer>,
    pub comments: Vec<PrComment>,
    pub reviews: Vec<PrReview>,
    pub threads: Vec<ReviewThread>,
    /// There are more comments than were loaded.
    pub truncated: bool,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum MergeState {
    Clean,
    /// Mergeable, but a check that isn't required failed or is pending.
    Unstable,
    /// The base branch's rules aren't met yet.
    Blocked,
    /// The rules need the branch to be up to date with its base.
    Behind,
    Conflicts,
    Unknown,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum MergeMethod {
    Merge,
    Squash,
    Rebase,
}

impl MergeMethod {
    fn api(self) -> &'static str {
        match self {
            Self::Merge => "MERGE",
            Self::Squash => "SQUASH",
            Self::Rebase => "REBASE",
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Label {
    pub id: String,
    pub name: String,
    /// Six hex digits.
    pub color: String,
}

/// Someone asked to review; `name` is a team's slug.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Reviewer {
    pub name: String,
    pub team: bool,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PrComment {
    pub author: Option<String>,
    pub body: String,
    pub created_at: String,
    pub url: String,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ReviewState {
    Approved,
    ChangesRequested,
    Commented,
    Dismissed,
    /// Started on GitHub but not submitted.
    Pending,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PrReview {
    pub state: ReviewState,
    pub comment: PrComment,
}

/// Which file of the diff a line number counts in.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub enum Side {
    #[serde(rename = "LEFT")]
    Old,
    #[serde(rename = "RIGHT")]
    New,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ReviewThread {
    pub id: String,
    pub path: String,
    /// The last line it's about in the current diff; `None` when that line is
    /// gone or the thread is about the whole file.
    pub line: Option<u32>,
    pub start_line: Option<u32>,
    /// The line it was written on.
    pub original_line: Option<u32>,
    pub side: Side,
    pub resolved: bool,
    pub outdated: bool,
    pub can_resolve: bool,
    pub can_reply: bool,
    /// The end of the diff it was written on.
    pub hunk: String,
    pub comments: Vec<ThreadComment>,
    /// It has more comments than were loaded.
    pub truncated: bool,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ThreadComment {
    /// REST ID, for replies.
    pub id: Option<u64>,
    /// Part of a review that's started on GitHub but not submitted.
    pub pending: bool,
    pub comment: PrComment,
}

/// A comment on a line (or `start_line..=line`) of the PR's diff.
#[derive(Debug, Clone, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub struct DraftComment {
    pub path: String,
    pub side: Side,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub start_line: Option<u32>,
    pub line: u32,
    pub body: String,
    /// The PR's head commit it was written on.
    pub head_oid: String,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ReviewVerdict {
    Comment,
    Approve,
    RequestChanges,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PrTransition {
    Close,
    Reopen,
    Draft,
    Ready,
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct NewPullRequest {
    pub title: String,
    pub body: String,
    /// `branch`, or `owner:branch` from a fork.
    pub head: String,
    pub base: String,
    pub draft: bool,
}

/// What a PR's labels and reviewers can be set to.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct PrChoices {
    pub labels: Vec<Label>,
    pub users: Vec<String>,
}

impl GitHub {
    pub async fn pull_request(&self, owner: &str, repo: &str, number: u64) -> Result<PrDetail> {
        detail_pages(owner, repo, number, |vars| self.graphql(DETAIL_QUERY, vars)).await
    }

    pub async fn pull_request_choices(&self, owner: &str, repo: &str) -> Result<PrChoices> {
        let mut out = PrChoices::default();
        let mut cursors = Cursors::new(["labels", "assignableUsers"]);
        for _ in 0..MAX_CHOICE_PAGES {
            let data = self.graphql(CHOICES_QUERY, cursors.vars(json!({ "owner": owner, "name": repo }))).await?;
            let (pages, more) = cursors.pages(&data["repository"], "labels and reviewers")?;
            out.labels.extend(pages[0].iter().filter_map(parse_label));
            out.users.extend(pages[1].iter().filter_map(|n| string(&n["login"])));
            if !more {
                break;
            }
        }
        out.users.sort_by_key(|u| u.to_lowercase());
        Ok(out)
    }

    /// Submits a review with its line comments in one request, so either all
    /// of it is posted or none.
    pub async fn submit_review(&self, pr_id: &str, head_oid: &str, verdict: ReviewVerdict, body: &str, comments: &[DraftComment]) -> Result<()> {
        let event = match verdict {
            ReviewVerdict::Comment => "COMMENT",
            ReviewVerdict::Approve => "APPROVE",
            ReviewVerdict::RequestChanges => "REQUEST_CHANGES",
        };
        let threads: Vec<Value> = comments
            .iter()
            .map(|c| {
                let mut v = json!({ "path": c.path, "line": c.line, "side": c.side, "body": c.body });
                if let Some(start) = c.start_line {
                    v["startLine"] = start.into();
                    v["startSide"] = json!(c.side);
                }
                v
            })
            .collect();
        let input = json!({ "pullRequestId": pr_id, "commitOID": head_oid, "event": event, "body": body, "threads": threads });
        self.mutate("addPullRequestReview", "AddPullRequestReviewInput", input).await
    }

    /// Posts one line comment right away.
    pub async fn comment_on_line(&self, owner: &str, repo: &str, number: u64, c: &DraftComment) -> Result<()> {
        let mut body = json!({ "body": c.body, "commit_id": c.head_oid, "path": c.path, "line": c.line, "side": c.side });
        if let Some(start) = c.start_line {
            body["start_line"] = start.into();
            body["start_side"] = json!(c.side);
        }
        self.send(reqwest::Method::POST, &format!("/repos/{owner}/{repo}/pulls/{number}/comments"), &body).await.map(|_| ())
    }

    /// Replies to the thread that starts with comment `first`.
    pub async fn reply_to_thread(&self, owner: &str, repo: &str, number: u64, first: u64, body: &str) -> Result<()> {
        let path = format!("/repos/{owner}/{repo}/pulls/{number}/comments/{first}/replies");
        self.send(reqwest::Method::POST, &path, &json!({ "body": body })).await.map(|_| ())
    }

    pub async fn set_thread_resolved(&self, thread_id: &str, resolved: bool) -> Result<()> {
        let (field, input) =
            if resolved { ("resolveReviewThread", "ResolveReviewThreadInput") } else { ("unresolveReviewThread", "UnresolveReviewThreadInput") };
        self.mutate(field, input, json!({ "threadId": thread_id })).await
    }

    /// Adds a comment to the PR's conversation.
    pub async fn comment_on_pull_request(&self, pr_id: &str, body: &str) -> Result<()> {
        self.mutate("addComment", "AddCommentInput", json!({ "subjectId": pr_id, "body": body })).await
    }

    /// Merges only while the PR's head is still `head_oid`.
    pub async fn merge_pull_request(&self, pr_id: &str, head_oid: &str, method: MergeMethod) -> Result<()> {
        let input = json!({ "pullRequestId": pr_id, "expectedHeadOid": head_oid, "mergeMethod": method.api() });
        self.mutate("mergePullRequest", "MergePullRequestInput", input).await
    }

    pub async fn change_pull_request(&self, pr_id: &str, to: PrTransition) -> Result<()> {
        let (field, input) = match to {
            PrTransition::Close => ("closePullRequest", "ClosePullRequestInput"),
            PrTransition::Reopen => ("reopenPullRequest", "ReopenPullRequestInput"),
            PrTransition::Draft => ("convertPullRequestToDraft", "ConvertPullRequestToDraftInput"),
            PrTransition::Ready => ("markPullRequestReadyForReview", "MarkPullRequestReadyForReviewInput"),
        };
        self.mutate(field, input, json!({ "pullRequestId": pr_id })).await
    }

    /// The PR's title and description as they are now.
    pub async fn pull_request_text(&self, pr_id: &str) -> Result<(String, String)> {
        let data = self.graphql("query($id: ID!) { node(id: $id) { ... on PullRequest { title body } } }", json!({ "id": pr_id })).await?;
        string(&data["node"]["title"]).zip(string(&data["node"]["body"])).ok_or(ApiError::NotFound)
    }

    pub async fn set_pull_request_text(&self, pr_id: &str, title: &str, body: &str) -> Result<()> {
        self.mutate("updatePullRequest", "UpdatePullRequestInput", json!({ "pullRequestId": pr_id, "title": title, "body": body })).await
    }

    /// Adds and removes labels by ID, leaving any others alone.
    pub async fn change_labels(&self, pr_id: &str, add: &[String], remove: &[String]) -> Result<()> {
        if !add.is_empty() {
            self.mutate("addLabelsToLabelable", "AddLabelsToLabelableInput", json!({ "labelableId": pr_id, "labelIds": add })).await?;
        }
        if !remove.is_empty() {
            self.mutate("removeLabelsFromLabelable", "RemoveLabelsFromLabelableInput", json!({ "labelableId": pr_id, "labelIds": remove })).await?;
        }
        Ok(())
    }

    /// Adds and removes review requests, leaving any others alone.
    pub async fn change_reviewers(&self, owner: &str, repo: &str, number: u64, add: &[Reviewer], remove: &[Reviewer]) -> Result<()> {
        let path = format!("/repos/{owner}/{repo}/pulls/{number}/requested_reviewers");
        for (method, who) in [(reqwest::Method::POST, add), (reqwest::Method::DELETE, remove)] {
            if !who.is_empty() {
                let names = |team: bool| who.iter().filter(|r| r.team == team).map(|r| r.name.as_str()).collect::<Vec<_>>();
                self.send(method, &path, &json!({ "reviewers": names(false), "team_reviewers": names(true) })).await?;
            }
        }
        Ok(())
    }

    /// Opens a pull request and returns its number.
    pub async fn create_pull_request(&self, owner: &str, repo: &str, pr: &NewPullRequest) -> Result<u64> {
        let body = json!({ "title": pr.title, "body": pr.body, "head": pr.head, "base": pr.base, "draft": pr.draft });
        let v = self.send(reqwest::Method::POST, &format!("/repos/{owner}/{repo}/pulls"), &body).await?;
        v["number"].as_u64().ok_or_else(|| incomplete("pull request", "GitHub omitted its number"))
    }

    /// Whether an open pull request merges into `branch`.
    pub async fn has_pull_requests_into(&self, owner: &str, repo: &str, branch: &str) -> Result<bool> {
        let query = r#"query($owner: String!, $name: String!, $base: String!) {
          repository(owner: $owner, name: $name) { pullRequests(states: OPEN, baseRefName: $base, first: 1) { totalCount } }
        }"#;
        let data = self.graphql(query, json!({ "owner": owner, "name": repo, "base": branch })).await?;
        let count = data["repository"]["pullRequests"]["totalCount"].as_u64();
        count.map(|n| n > 0).ok_or_else(|| incomplete("pull requests", "GitHub omitted the count"))
    }

    async fn mutate(&self, field: &str, input_type: &str, input: Value) -> Result<()> {
        let query = format!("mutation($input: {input_type}!) {{ {field}(input: $input) {{ clientMutationId }} }}");
        self.graphql(&query, json!({ "input": input })).await.map(|_| ())
    }

    async fn send(&self, method: reqwest::Method, path: &str, body: &Value) -> Result<Value> {
        let resp = Self::check(self.req(method, path).json(body).send().await.map_err(net)?).await?;
        resp.json().await.map_err(net)
    }
}

/// Where each of several connections of one query got to.
struct Cursors<const N: usize> {
    names: [&'static str; N],
    after: [Option<String>; N],
}

impl<const N: usize> Cursors<N> {
    fn new(names: [&'static str; N]) -> Self {
        Self { names, after: [const { None }; N] }
    }

    /// `vars` plus each connection's cursor, in a variable of its name.
    fn vars(&self, mut vars: Value) -> Value {
        for (name, after) in self.names.iter().zip(&self.after) {
            vars[*name] = json!(after);
        }
        vars
    }

    /// Each connection's nodes, and whether any has another page. One that's
    /// done keeps its last cursor, so later pages of it are empty.
    fn pages<'a>(&mut self, parent: &'a Value, resource: &str) -> Result<([&'a [Value]; N], bool)> {
        let mut out: [&[Value]; N] = [&[]; N];
        let mut any = false;
        for i in 0..N {
            let page = &parent[self.names[i]];
            out[i] = page["nodes"].as_array().ok_or_else(|| incomplete(resource, "GitHub omitted the page nodes"))?;
            let more = page["pageInfo"]["hasNextPage"].as_bool().ok_or_else(|| incomplete(resource, "GitHub omitted pagination information"))?;
            let end = string(&page["pageInfo"]["endCursor"]).filter(|c| !c.is_empty());
            if more && (end.is_none() || end == self.after[i]) {
                return Err(incomplete(resource, "GitHub omitted the next cursor"));
            }
            self.after[i] = end.or(self.after[i].take());
            any |= more;
        }
        Ok((out, any))
    }
}

async fn detail_pages<F>(owner: &str, repo: &str, number: u64, mut graphql: impl FnMut(Value) -> F) -> Result<PrDetail>
where
    F: Future<Output = Result<Value>>,
{
    let resource = format!("pull request #{number}");
    let mut cursors = Cursors::new(["comments", "reviews", "reviewThreads"]);
    let mut out: Option<PrDetail> = None;
    for page in 1..=MAX_DETAIL_PAGES {
        let data = graphql(cursors.vars(json!({ "owner": owner, "name": repo, "number": number }))).await?;
        let pr = &data["repository"]["pullRequest"];
        if pr.is_null() {
            return Err(ApiError::NotFound);
        }
        let ([comments, reviews, threads], more) = cursors.pages(pr, &resource)?;
        let d = match &mut out {
            Some(d) => d,
            None => out.insert(parse_detail(&data["repository"]).ok_or_else(|| incomplete(&resource, "GitHub omitted its ID or commits"))?),
        };
        d.comments.extend(comments.iter().map(|n| parse_comment(n, "createdAt")));
        d.reviews.extend(reviews.iter().map(parse_review));
        d.threads.extend(threads.iter().filter_map(parse_thread));
        d.truncated = more && page == MAX_DETAIL_PAGES;
        if !more {
            break;
        }
    }
    out.ok_or(ApiError::NotFound)
}

fn string(v: &Value) -> Option<String> {
    v.as_str().map(str::to_string)
}

fn parse_label(n: &Value) -> Option<Label> {
    Some(Label { id: string(&n["id"])?, name: string(&n["name"])?, color: string(&n["color"]).unwrap_or_default() })
}

/// Everything but the paged connections.
fn parse_detail(repo: &Value) -> Option<PrDetail> {
    let n = &repo["pullRequest"];
    let text = |v: &Value| string(v).unwrap_or_default();
    let nodes = |v: &Value| v["nodes"].as_array().cloned().unwrap_or_default();
    let permission = repo["viewerPermission"].as_str().unwrap_or_default();
    let can_push = matches!(permission, "WRITE" | "MAINTAIN" | "ADMIN");
    let mut merge_methods: Vec<MergeMethod> =
        [("mergeCommitAllowed", MergeMethod::Merge), ("squashMergeAllowed", MergeMethod::Squash), ("rebaseMergeAllowed", MergeMethod::Rebase)]
            .into_iter()
            .filter(|(field, _)| repo[*field] == true)
            .map(|(_, m)| m)
            .collect();
    merge_methods.sort_by_key(|m| repo["viewerDefaultMergeMethod"] != m.api());
    Some(PrDetail {
        id: string(&n["id"])?,
        number: n["number"].as_u64()?,
        title: text(&n["title"]),
        body: text(&n["body"]),
        url: text(&n["url"]),
        status: pr_status(&n["state"]),
        is_draft: n["isDraft"] == true,
        author: string(&n["author"]["login"]),
        created_at: text(&n["createdAt"]),
        base_ref: text(&n["baseRefName"]),
        base_oid: string(&n["baseRefOid"])?,
        head_ref: text(&n["headRefName"]),
        head_oid: string(&n["headRefOid"])?,
        is_cross_repository: n["isCrossRepository"] == true,
        mergeable: match n["mergeable"].as_str() {
            Some("MERGEABLE") => Some(true),
            Some("CONFLICTING") => Some(false),
            _ => None,
        },
        merge_state: match n["mergeStateStatus"].as_str() {
            Some("CLEAN" | "HAS_HOOKS") => MergeState::Clean,
            Some("UNSTABLE") => MergeState::Unstable,
            Some("BLOCKED") => MergeState::Blocked,
            Some("BEHIND") => MergeState::Behind,
            Some("DIRTY") => MergeState::Conflicts,
            _ => MergeState::Unknown,
        },
        merge_queue: n["isMergeQueueEnabled"] == true,
        review_decision: string(&n["reviewDecision"]),
        can_update: n["viewerCanUpdate"] == true,
        is_author: n["viewerDidAuthor"] == true,
        can_triage: can_push || permission == "TRIAGE",
        can_push,
        merge_methods,
        deletes_branch: repo["deleteBranchOnMerge"] == true,
        labels: nodes(&n["labels"]).iter().filter_map(parse_label).collect(),
        reviewers: nodes(&n["reviewRequests"])
            .iter()
            .filter_map(|r| {
                let r = &r["requestedReviewer"];
                let team = r["__typename"] == "Team";
                Some(Reviewer { name: string(if team { &r["slug"] } else { &r["login"] })?, team })
            })
            .collect(),
        comments: Vec::new(),
        reviews: Vec::new(),
        threads: Vec::new(),
        truncated: false,
    })
}

fn parse_comment(n: &Value, date: &str) -> PrComment {
    PrComment {
        author: string(&n["author"]["login"]),
        body: string(&n["body"]).unwrap_or_default(),
        created_at: string(&n[date]).unwrap_or_default(),
        url: string(&n["url"]).unwrap_or_default(),
    }
}

fn parse_review(n: &Value) -> PrReview {
    let state = match n["state"].as_str() {
        Some("APPROVED") => ReviewState::Approved,
        Some("CHANGES_REQUESTED") => ReviewState::ChangesRequested,
        Some("DISMISSED") => ReviewState::Dismissed,
        Some("PENDING") => ReviewState::Pending,
        _ => ReviewState::Commented,
    };
    PrReview { state, comment: parse_comment(n, "submittedAt") }
}

fn parse_thread(n: &Value) -> Option<ReviewThread> {
    let number = |v: &Value| v.as_u64().and_then(|n| u32::try_from(n).ok());
    let nodes = n["comments"]["nodes"].as_array().filter(|c| !c.is_empty())?;
    let whole_file = n["subjectType"] == "FILE";
    let line = number(&n["line"]).filter(|_| !whole_file);
    // A BigInt, which GitHub sends as a string.
    let id = |v: &Value| v.as_u64().or_else(|| v.as_str()?.parse().ok());
    let hunk = nodes[0]["diffHunk"].as_str().unwrap_or_default();
    let skip = hunk.lines().count().saturating_sub(4);
    Some(ReviewThread {
        id: string(&n["id"])?,
        path: string(&n["path"])?,
        start_line: number(&n["startLine"]).filter(|s| line.is_some_and(|l| *s < l)),
        line,
        original_line: number(&n["originalLine"]).filter(|_| !whole_file),
        side: if n["diffSide"] == "LEFT" { Side::Old } else { Side::New },
        resolved: n["isResolved"] == true,
        outdated: n["isOutdated"] == true,
        can_resolve: n["viewerCanResolve"] == true || n["viewerCanUnresolve"] == true,
        can_reply: n["viewerCanReply"] == true,
        hunk: if whole_file { String::new() } else { hunk.lines().skip(skip).filter(|l| !l.starts_with("@@")).collect::<Vec<_>>().join("\n") },
        comments: nodes
            .iter()
            .map(|c| ThreadComment { id: id(&c["fullDatabaseId"]), pending: c["state"] == "PENDING", comment: parse_comment(c, "createdAt") })
            .collect(),
        truncated: n["comments"]["pageInfo"]["hasNextPage"] == true,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn page(nodes: Value, next: Option<&str>) -> Value {
        json!({ "nodes": nodes, "pageInfo": { "hasNextPage": next.is_some(), "endCursor": next } })
    }

    fn detail(comments: Value, threads: Value) -> Value {
        json!({ "repository": {
            "viewerPermission": "WRITE", "mergeCommitAllowed": true, "squashMergeAllowed": true, "rebaseMergeAllowed": false,
            "viewerDefaultMergeMethod": "SQUASH", "deleteBranchOnMerge": false,
            "pullRequest": {
                "id": "PR_1", "number": 7, "title": "T", "body": "B", "state": "OPEN", "isDraft": false,
                "baseRefName": "main", "baseRefOid": "b", "headRefName": "f", "headRefOid": "h",
                "mergeable": "UNKNOWN", "mergeStateStatus": "BLOCKED", "viewerCanUpdate": true, "viewerDidAuthor": false,
                "labels": { "nodes": [{ "id": "L1", "name": "bug", "color": "ff0000" }] },
                "reviewRequests": { "nodes": [
                    { "requestedReviewer": null },
                    { "requestedReviewer": { "__typename": "User", "login": "bob" } },
                    { "requestedReviewer": { "__typename": "Team", "slug": "core" } }
                ] },
                "comments": comments, "reviews": page(json!([{ "state": "APPROVED", "body": "", "submittedAt": "s" }]), None), "reviewThreads": threads
            }
        } })
    }

    #[tokio::test]
    async fn reads_every_page_of_a_pull_request() {
        let thread = |id: &str, kind: &str| {
            json!({
                "id": id, "path": "a.rs", "line": 9, "startLine": 9, "diffSide": "LEFT", "subjectType": kind, "isOutdated": false,
                "viewerCanUnresolve": true, "isResolved": true, "viewerCanReply": true,
                "comments": { "pageInfo": { "hasNextPage": false }, "nodes": [
                    { "fullDatabaseId": "4936550066", "state": "SUBMITTED", "body": "x", "diffHunk": "@@ -1 +1 @@\n a\n-b" }
                ] }
            })
        };
        let mut calls = Vec::new();
        let d = detail_pages("o", "r", 7, |vars| {
            let first = calls.is_empty();
            calls.push(vars);
            // The reviews are done after one page and are asked for past the end.
            let mut data = if first {
                detail(page(json!([{ "body": "1" }]), Some("c1")), page(json!([thread("T1", "LINE")]), None))
            } else {
                detail(page(json!([{ "body": "2" }]), None), page(json!([thread("T2", "FILE")]), None))
            };
            if !first {
                data["repository"]["pullRequest"]["reviews"]["nodes"] = json!([]);
            }
            std::future::ready(Ok(data))
        })
        .await
        .unwrap();
        assert_eq!(calls.len(), 2);
        assert_eq!(calls[1]["comments"], "c1");
        assert_eq!(calls[1]["reviews"], Value::Null);
        assert_eq!(d.comments.iter().map(|c| c.body.as_str()).collect::<Vec<_>>(), ["1", "2"]);
        assert_eq!(d.reviews.len(), 1);
        assert_eq!(d.merge_methods, [MergeMethod::Squash, MergeMethod::Merge]);
        assert_eq!((d.mergeable, d.merge_state, d.can_push, d.truncated), (None, MergeState::Blocked, true, false));
        assert_eq!(d.reviewers, [Reviewer { name: "bob".into(), team: false }, Reviewer { name: "core".into(), team: true }]);
        let [line, file] = &d.threads[..] else { panic!("{:?}", d.threads) };
        // One line isn't a range, and a big ID fits.
        assert_eq!((line.line, line.start_line, line.side, line.can_resolve), (Some(9), None, Side::Old, true));
        assert_eq!((line.comments[0].id, line.hunk.as_str()), (Some(4936550066), " a\n-b"));
        assert_eq!(file.line, None);
    }

    #[tokio::test]
    async fn a_pull_request_that_is_missing_or_cut_short_is_an_error() {
        let missing = detail_pages("o", "r", 7, |_| std::future::ready(Ok(json!({ "repository": { "pullRequest": null } })))).await;
        assert!(matches!(missing, Err(ApiError::NotFound)));
        let stuck = detail_pages("o", "r", 7, |_| std::future::ready(Ok(detail(page(json!([]), Some("c")), page(json!([]), None))))).await;
        assert!(stuck.is_err(), "a cursor that doesn't move must not loop");
        let no_threads = detail_pages("o", "r", 7, |_| std::future::ready(Ok(detail(page(json!([]), None), Value::Null)))).await;
        assert!(no_threads.is_err());
    }
}
