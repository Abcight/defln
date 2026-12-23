# Defln Monorepo Philosophy

This text aims to describe the reasoning behind certain decisions made throughout this repository, as well as the principles I expect prospective maintainers to apply when working with defln code.

# False Dichotomies and High Standards

People are taught from an early age that sacrifices have to be made. That you can be a great writer but neglect mathematics. That you can develop fantastic musical ability and skip out on PE. That it's fine for a nerd to be adept at informatics but socially awkward.

Similar ideas bleed into the decision-making process of engineers daily. That we must sacrifice iteration speed for correctness, that robust code can't be simple, that there is always a choice to be made.

In my experience at a certain tech giant, the company would look for engineers who are socially adept, have a strong grasp of informatics, and are willing to learn. Likewise, we'd be expected to perform well in both soft and hard skills. It's never "intention vs. effect": you need to showcase both good intentions and meaningful results (intersection!).

This *"have your cake and eat it too"* mentality is the backbone of my personal projects and should be applied throughout this repository. I don't want complex code that's fast. I don't want simple code that's slow. I want simple code that's fast, robust, and handles edge cases properly. Similarly, I don't wish to work with people who are great engineers but socially inept. I reject the cultural compartmentalization of human ability, and I want to work with maintainers who are well versed in informatics, the arts, and mathematics, and who are great at articulating their thoughts... or, at the very least, are positive and optimistic about growing into that version of themselves over time.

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

To me, this split is another false dichotomy, and I propose an "eat your cake and have it too" approach, or shortly, "Defln Style":

| Dimension | Defln Style ("Eat your cake and have it too") |
| :--- | :--- |
| **Core priority** | The simplest *correct* implementation; ship clean interfaces fast and iterate, get semantics right upfront, but allow their evolution |
| **Correctness & consistency** | Strict correctness and consistency are non-negotiable |
| **Completeness** | Aims to cover all foreseeable cases cleanly |
| **Typical trade-off** | No boilerplate and no sharp edges in user code, simple internals, fast adoption, evolution-focused mindset |
| **Classic examples** | Your future work under this repository |

Why? It's not the early 2000s anymore, and I fully believe that the Software Engineering space has matured deeply enough to support this exact philosophy. As the tooling gets better, so does our code, and as the combined knowledge and experience of the developers grows, so does our ability to produce better systems.

I believe these rules are more than reasonable by today's standards, and I expect them to be upheld.

## Nothing Is Ever Finished: Eventual Compliance

In systems design, we sometimes speak of systems that are "eventually consistent." This usually means that, in the absence of further updates, a system will eventually converge on a consistent state. For example, a backend service backed by a replicated database may show different results to different users at a given moment due to routing, but once replication catches up, the results should be consistent for everyone.

Similarly, I think the rules pertaining to this repository should follow the same principle. I don't think it's possible to ever achieve a "right" state of the code. Rather, a "right" state can be thought of as a limit that we approach ever more closely without necessarily reaching it. I don't expect you to get things right immediately, but I want this repository *converging* on that state, endlessly.

This flexibility is what allows the high standard described in the previous section thrive, instead of suffocating your progress.

**Hard rule:** While it may be fine for a given branch, including master, to be left in a dirty "working on convergence" state, any *release* commit/tag must be clean, meaning, as close to "right" as feasible.

