= Method

Each task is given to an agent in a worktree of its own. Agents run side by
side; none waits for another, and none shares a working copy. The developer's
only recurring duty is _review_: a diff, comments on its lines, and a verdict.
Comments sent at once are answered at once; a review that approves lets the
agent commit.

== Review as attention

Let $T$ be the set of open tasks and $R$ the reviewer. In each step the
reviewer attends to the task whose diff most needs it,
$ "Review"(T) = "softmax"((Q K^top) / sqrt(d_k)) V, $
where $Q$ is what the reviewer wants, $K$ what each agent changed and $V$ the
diff itself. Scaling by $sqrt(d_k)$ keeps the reviewer from attending to one
agent only, which we found in early pilots to be the main failure mode.

== Agents talking to agents

An agent may ask for a new agent, or message one, once the developer allows
it. Follow-up work is thus handed on instead of queued, and the developer
remains the only one who can start work.
