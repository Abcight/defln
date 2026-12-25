# Defln Monorepo Philosophy

This text aims to describe the reasoning behind certain decisions made throughout this repository, as well as the principles I expect prospective maintainers to apply when working with defln code. Be advised that the contents of this document may evolve, reflecting shifts in my perspective.

## False Dichotomies and High Standards

People are taught from an early age that sacrifices have to be made. That you can be a great writer but neglect mathematics. That you can develop fantastic musical ability and skip out on PE. That it's fine for a nerd to be adept at computer science but socially awkward.

Similar ideas bleed into the decision-making process of engineers daily. That we must sacrifice iteration speed for correctness, that robust code can't be simple, that there is always a choice to be made.

In my experience at a certain tech giant, the company would look for engineers who are socially adept, have a strong grasp of informatics, and are willing to learn. Likewise, we'd be expected to perform well in both soft and hard skills. It's never "intention vs. effect": you need to showcase both good intentions and meaningful results (intersection!).

This *"have your cake and eat it too"* mentality is the backbone of my personal projects and should be applied throughout this repository. I don't want complex code that's fast. I don't want simple code that's slow. I want simple code that's fast, robust, and handles edge cases properly. Similarly, I don't wish to work with people who are great engineers but socially inept. I reject the cultural compartmentalization of human ability, and I want to work with maintainers who are well versed in computer science, the arts, and mathematics, and who are great at articulating their thoughts... or, at the very least, are positive and optimistic about growing into that version of themselves over time.

Keep this in mind, as you will see this logic permeate this repository and your interactions with me, should there be any.

## Worse is Worse

In 1989, Richard P. Gabriel presented what would later become known as "Worse Is Better." In his essay, he contrasted two philosophies of software design, which he dubbed the "New Jersey style" and the "MIT style."

A simplfied breakdown of the styles is as such

| Dimension | New Jersey style ("Worse is Better") | MIT style ("The Right Thing") |
| :--- | :--- | :--- |
| **Core priority** | Simple implementation; ship fast and iterate | Simple, clean interface; get semantics right upfront |
| **Correctness & consistency** | Willing to bend or leak edge cases to callers | Strict correctness and consistency are non-negotiable |
| **Completeness** | Can be partial if it spreads quickly | Aims to cover all cases cleanly |
| **Typical trade-off** | Boilerplate or sharp edges in user code | Heavier internals, slower adoption, harder evolution |
| **Classic examples** | Unix, C, TCP/IP, x86 | Lisp machines, Multics, formal/heavyweight stacks |

To me, this split is another false dichotomy. More importantly, I deliberately refuse the vocabulary of "trade-offs." I use the word *tension* instead. The moment you label something a trade-off, you give yourself permission to stop looking for the design that dissolves it. Treating apparent trade-offs as *unsolved problems* is how you push ambitious ideas forward.

So I propose a "have your cake and eat it too" approach, or simply, **Defln Style**:

| Dimension | Defln Style ("Have your cake and eat it too") |
| :--- | :--- |
| **Core priority** | The simplest *correct* implementation; quickly ship simple internals, clean interfaces, with semantics designed upfront while still allowing evolution |
| **Correctness & consistency** | Strict correctness and consistency are non-negotiable |
| **Completeness** | Covers all foreseeable cases cleanly, with no boilerplate or sharp edges leaked into user code |
| **Demands** | Higher upfront thought and relentless refactoring; compromises are shipped only when reconciliation isn't yet found, and are never treated as settled |
| **Classic examples** | Your future work under this repository |

Why? It's not the 90's anymore, and I fully believe that the Software Engineering space has matured enough to support this exact philosophy. As the tooling gets better, so does our code, and as the combined knowledge and experience of the developers grows, so does our ability to produce better systems.

I believe these rules are more than reasonable by today's standards, and I expect them to be upheld.

## Nothing Is Ever Finished: Eventual Compliance

Refusing to accept trade-offs sounds like a recipe for never shipping, unless you pair it with the right model of progress.

In systems design, we sometimes speak of systems that are "eventually consistent." This usually means that, in the absence of further updates, a system will eventually converge on a consistent state. For example, a backend service backed by a replicated database may show different results to different users at a given moment due to routing, but once replication catches up, the results should be consistent for everyone.

Similarly, I think the rules pertaining to this repository should follow the same principle. I don't think it's possible to ever achieve a "right" state of the code. Rather, a "right" state can be thought of as a limit that we approach ever more closely without necessarily reaching it. I don't expect you to get things right immediately, but I want this repository *converging* on that state, endlessly.

This flexibility is what allows the high standard described in the previous section to thrive, instead of suffocating progress.

> [!IMPORTANT]
> **Hard rule:** While it may be fine for a given branch, including master, to be left in a dirty "working on convergence" state, any *release* commit/tag must be clean, meaning, as close to "right" as feasible. Concretely, the *release* version must not deliberately surface any apparent "convergence debt" to the user. It is fine to make a mistake and fix it later, but it is *never* fine to plan deficiencies.

## The Language Does Matter, So It Doesn't

Software engineers will confidently proclaim that a programming language is merely a tool of expression and that it doesn't matter which one you choose, because software engineering goes deeper than such superficial choices.

I think this is a truism, but not for the reasons most claim. Consider this snippet written in C#.

```cs
using System.Diagnostics;

var timer = Stopwatch.StartNew();
long total = 0;

for (int i = 0; i < 100_000; i++)
	total += SumTree(BuildTree(10, i));

Console.WriteLine($"{total} in {timer.ElapsedMilliseconds} ms");

static Node? BuildTree(int depth, int value) =>
	depth == 0
		? null
		: new Node(
			value,
			BuildTree(depth - 1, value),
			BuildTree(depth - 1, value + 1));

static long SumTree(Node? node) =>
	node is null ? 0 : node.Value + SumTree(node.Left) + SumTree(node.Right);

record Node(int Value, Node? Left, Node? Right);
```

On my reference device, this takes about **1.38 seconds**. Here's the same algorithm in Rust.

```rs
use std::time::Instant;

struct Node {
	value: i32,
	left: Option<Box<Node>>,
	right: Option<Box<Node>>,
}

fn main() {
	let timer = Instant::now();
	let mut total = 0i64;

	for i in 0..100_000 {
		total += sum_tree(&build_tree(10, i));
	}

	println!("{total} in {} ms", timer.elapsed().as_millis());
}

fn build_tree(depth: u32, value: i32) -> Option<Box<Node>> {
	if depth == 0 {
		return None;
	}
	Some(Box::new(Node {
		value,
		left: build_tree(depth - 1, value),
		right: build_tree(depth - 1, value + 1),
	}))
}

fn sum_tree(node: &Option<Box<Node>>) -> i64 {
	let Some(node) = node else {
		return 0;
	};
	node.value as i64 + sum_tree(&node.left) + sum_tree(&node.right)
}
```

On the same device, in release mode, this takes about **5.06 seconds**. Both snippets are idiomatic and implement the same algorithm.

Why is Rust slower here? Because this particular workload happens to lend itself exceptionally well to generational garbage collection. Indeed, let's take advantage of our knowledge of the lifetimes of these objects and switch to, say, bump allocation:

```rs
use bumpalo::Bump;
use std::time::Instant;

struct Node<'a> {
	value: i32,
	left: Option<&'a Node<'a>>,
	right: Option<&'a Node<'a>>,
}

fn main() {
	let timer = Instant::now();
	let mut arena = Bump::new();
	let mut total = 0i64;

	for i in 0..100_000 {
		total += sum_tree(build_tree(&arena, 10, i));
		arena.reset();
	}

	println!("{total} in {} ms", timer.elapsed().as_millis());
}

fn build_tree<'a>(arena: &'a Bump, depth: u32, value: i32) -> Option<&'a Node<'a>> {
	if depth == 0 {
		return None;
	}
	Some(arena.alloc(Node {
		value,
		left: build_tree(arena, depth - 1, value),
		right: build_tree(arena, depth - 1, value + 1),
	}))
}

fn sum_tree(node: Option<&Node>) -> i64 {
	let Some(node) = node else {
		return 0;
	};
	node.value as i64 + sum_tree(node.left) + sum_tree(node.right)
}
```

This takes about **0.47 seconds**, nearly **11 times as fast** as the first Rust snippet, and finally beats the C# example, where the choice of a well-fitted memory management strategy was made implicitly not by you, but by whoever at Microsoft said so.

A programming language is more than "just a tool." Every programming language comes with a set of assumptions and decisions made on your behalf by the people who designed it. Languages come with runtimes, which may be as minimal as Rust's or constitute complex systems in their own right, as is the case with C# and .NET. The seemingly innocuous choice of a programming language can silently introduce a massive system into your architecture and fundamentally change the way you reason about your infrastructure.

And yet, the better you understand these assumptions, the less constrained you are by them. In a sense, the more you understand why the language matters, the less the language matters.

> [!IMPORTANT]
> **Hard rule:** Rust is the primary language of this repository and should be used wherever possible. This uniformity simplifies architectural reasoning, code reuse, and allows any maintainer to confidently work on any crate they want to.

I suggest keeping this whole section in mind. If you ever catch yourself thinking, "Java would be a better fit for this workload...", please, hold on to that thought. Why is that? What is it about Java that makes it well suited? Could the same benefits be achieved in Rust, as in the Bumpalo example?

These are important questions. Please don't dismiss them simply because the choice of programming language has already been made.

## On Disagreement and Authority

You most likely gathered by now that I have strong opinions about how software should be built. Similarly, I'm selective when it comes to my peers.

I expect maintainers to exercise independent judgment, challenge decisions, and articulate disagreements. This extends to decisions I've made myself. I have no interest in surrounding myself with people who agree with me out of convenience.

That said, this repository is an expression of a particular engineering philosophy, and I intend to preserve it. While I'm open to being convinced otherwise on virtually any technical matter, I reserve the final say on its direction.

I expect disagreements to be approached in good faith. I also expect choices to be respected once made, though, the arrival of new evidence is always a good reason to revisit an old conclusion.

You don't need to agree with every decision I've made to contribute here. You should, however, find yourself broadly aligned with what I'm trying to accomplish.