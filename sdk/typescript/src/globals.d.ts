// The generated fetch client (src/gen) references the DOM `BodyInit` type,
// which `@types/node` does not declare globally. Declare it in terms of the
// global `RequestInit` so the package type-checks without the DOM lib.
type BodyInit = NonNullable<RequestInit['body']>;
