import { describe, expect, test } from "vitest";

import * as loroJs from "../src/index";
import { loadRustReference } from "./support/rust-reference";

const rust = loadRustReference();
const ENGINES = [
  ["loro.js", loroJs] as const,
  ...(rust === undefined ? [] : [["loro-crdt", rust] as const]),
];

function buildBookDoc(runtime: typeof loroJs) {
  const doc = new runtime.LoroDoc();
  const store = doc.getMap("store");
  store.set("books", [
    {
      title: "1984",
      author: "George Orwell",
      price: 10,
      available: true,
      isbn: "978-0451524935",
    },
    { title: "Animal Farm", author: "George Orwell", price: 8, available: true },
    {
      title: "Brave New World",
      author: "Aldous Huxley",
      price: 12,
      available: false,
      isbn: "978-0060850524",
    },
    {
      title: "Fahrenheit 451",
      author: "Ray Bradbury",
      price: 9,
      available: true,
      isbn: "978-1451673319",
    },
    {
      title: "The Great Gatsby",
      author: "F. Scott Fitzgerald",
      price: null,
      available: true,
    },
    { title: "To Kill a Mockingbird", author: "Harper Lee", price: 11, available: true },
    {
      title: "The Catcher in the Rye",
      author: "J.D. Salinger",
      price: 10,
      available: false,
    },
    { title: "Lord of the Flies", author: "William Golding", price: 9, available: true },
    { title: "Pride and Prejudice", author: "Jane Austen", price: 7, available: true },
    { title: "The Hobbit", author: "J.R.R. Tolkien", price: 14, available: true },
  ]);
  store.set("featured_author", "George Orwell");
  store.set("min_price", 10);
  store.set("featured_authors", ["George Orwell", "Jane Austen"]);

  const project = doc.getMap("project");
  project.set("name", "Launch Plan");
  project.set("tasks", [
    { id: 1, title: "Storyboard slides", assignee: "amy", status: "in-progress" },
    { id: 2, title: "Budget review", assignee: "li", status: "todo" },
    { id: 3, title: "Finalize keynote deck", assignee: "amy", status: "done" },
  ]);

  const drafts = doc.getList("drafts");
  drafts.push({ title: "slide walkthrough" });
  drafts.push({ title: "executive summary" });
  drafts.push({ title: "slide qa checklist" });

  const todos = doc.getList("todos");
  todos.push({ title: "Wire up auth", status: "done" });
  todos.push({ title: "Polish animation", status: "doing" });
  todos.push({ title: "Ship launch blog", status: "done" });

  doc.commit();
  return doc;
}

describe.each(ENGINES)("JSONPath parity (%s)", (_name, runtime) => {
  test("selectors, unions, slices, filters, root references, and discord queries", () => {
    const doc = buildBookDoc(runtime);

    expect(doc.JSONPath("$")).toEqual([doc.toJSON()]);
    expect(doc.JSONPath("$['store'].books[0].title")).toEqual(["1984"]);
    expect(doc.JSONPath("$['store']['books'][0]['title']")).toEqual(["1984"]);
    expect(doc.JSONPath("$['store'].books[*].title")).toEqual([
      "1984",
      "Animal Farm",
      "Brave New World",
      "Fahrenheit 451",
      "The Great Gatsby",
      "To Kill a Mockingbird",
      "The Catcher in the Rye",
      "Lord of the Flies",
      "Pride and Prejudice",
      "The Hobbit",
    ]);
    expect(doc.JSONPath("$..title")).toHaveLength(19);
    expect(doc.JSONPath("$['store'].books[0,2].title")).toEqual([
      "1984",
      "Brave New World",
    ]);
    expect(doc.JSONPath("$['store'].books[0]['title','author']")).toEqual([
      "1984",
      "George Orwell",
    ]);
    expect(doc.JSONPath("$['store'].books[-2,-1].title")).toEqual([
      "Pride and Prejudice",
      "The Hobbit",
    ]);
    expect(doc.JSONPath("$['store'].books[0:3].title")).toEqual([
      "1984",
      "Animal Farm",
      "Brave New World",
    ]);
    expect(doc.JSONPath("$['store'].books[0:5:2].title")).toEqual([
      "1984",
      "Brave New World",
      "The Great Gatsby",
    ]);
    expect(doc.JSONPath("$['store'].books[-2:].title")).toEqual([
      "Pride and Prejudice",
      "The Hobbit",
    ]);
    expect(doc.JSONPath("$['store'].books[0, 'x']")).toHaveLength(1);
    expect(doc.JSONPath("$['store'].books[0:2:0]")).toEqual([]);
    expect(doc.JSONPath("$['store'].books[::-1].title")).toHaveLength(10);
    expect((doc.JSONPath("$['store'].books[::-1].title") as string[])[0]).toBe(
      "The Hobbit",
    );

    expect(doc.JSONPath("$['store'].books[?(@.title == '1984')].title")).toEqual([
      "1984",
    ]);
    expect(doc.JSONPath("$['store'].books[?(@.title contains 'Farm')].title")).toEqual([
      "Animal Farm",
    ]);
    expect(
      (doc.JSONPath("$..[?(@.author contains 'Orwell')].title") as string[]).sort(),
    ).toEqual(["1984", "Animal Farm"]);
    expect(
      doc.JSONPath(
        `$['store'].books[?(@.author == "George Orwell" && @.price < 10)].title`,
      ),
    ).toEqual(["Animal Farm"]);
    expect(
      (
        doc.JSONPath(
          `$['store'].books[?(@.author == "George Orwell" || @.price >= 10)].title`,
        ) as string[]
      ).sort(),
    ).toEqual([
      "1984",
      "Animal Farm",
      "Brave New World",
      "The Catcher in the Rye",
      "The Hobbit",
      "To Kill a Mockingbird",
    ]);
    expect(
      (
        doc.JSONPath(
          `$['store'].books[?(@.author == "George Orwell" && (@.price < 10 || @.available == true))].title`,
        ) as string[]
      ).sort(),
    ).toEqual(["1984", "Animal Farm"]);
    expect(doc.JSONPath("$['store'].books[?(!(@.available == false))].title")).toEqual([
      "1984",
      "Animal Farm",
      "Fahrenheit 451",
      "The Great Gatsby",
      "To Kill a Mockingbird",
      "Lord of the Flies",
      "Pride and Prejudice",
      "The Hobbit",
    ]);
    expect(
      (
        doc.JSONPath(
          `$['store'].books[?(@.author in ["George Orwell", "Jane Austen"])].title`,
        ) as string[]
      ).sort(),
    ).toEqual(["1984", "Animal Farm", "Pride and Prejudice"]);
    expect(
      (
        doc.JSONPath(`$['store'].books[?(@.price in [7, 10, 14])].title`) as string[]
      ).sort(),
    ).toEqual(["1984", "Pride and Prejudice", "The Catcher in the Rye", "The Hobbit"]);
    expect(
      (
        doc.JSONPath(`$['store'].books[?(@.price in [null, 9])].title`) as string[]
      ).sort(),
    ).toEqual(["Fahrenheit 451", "Lord of the Flies", "The Great Gatsby"]);
    expect(
      (
        doc.JSONPath(
          `$..[?(@.author in ["George Orwell", "Ray Bradbury"])].title`,
        ) as string[]
      ).sort(),
    ).toEqual(["1984", "Animal Farm", "Fahrenheit 451"]);
    expect(
      (
        doc.JSONPath(
          "$.store.books[?(@.author in $.store.featured_authors)].title",
        ) as string[]
      ).sort(),
    ).toEqual(["1984", "Animal Farm", "Pride and Prejudice"]);
    expect(
      doc.JSONPath(
        "$['store'].books[?(@.price >= 10 && @.available == true && @.title contains '1984')].title",
      ),
    ).toEqual(["1984"]);
    expect(
      doc.JSONPath(
        `$['store'].books[?(@.author == "George Orwell" && @.title != "1984")].title`,
      ),
    ).toEqual(["Animal Farm"]);
    expect(
      (
        doc.JSONPath(
          "$['store'].books[?(@.price == null || @.price < 10)].title",
        ) as string[]
      ).sort(),
    ).toEqual([
      "Animal Farm",
      "Fahrenheit 451",
      "Lord of the Flies",
      "Pride and Prejudice",
      "The Great Gatsby",
    ]);
    expect(
      (
        doc.JSONPath(
          "$.store.books[?(@.author == $.store.featured_author)].title",
        ) as string[]
      ).sort(),
    ).toEqual(["1984", "Animal Farm"]);
    expect(
      (
        doc.JSONPath("$.store.books[?(@.price > $.store.min_price)].title") as string[]
      ).sort(),
    ).toEqual(["Brave New World", "The Hobbit", "To Kill a Mockingbird"]);
    expect(
      (
        doc.JSONPath(
          "$.store.books[?(@.author != $.store.featured_author)].title",
        ) as string[]
      ).sort(),
    ).toEqual([
      "Brave New World",
      "Fahrenheit 451",
      "Lord of the Flies",
      "Pride and Prejudice",
      "The Catcher in the Rye",
      "The Great Gatsby",
      "The Hobbit",
      "To Kill a Mockingbird",
    ]);
    expect(
      (
        doc.JSONPath(
          "$.store.books[?(@.author == $.store.featured_author && @.price <= $.store.min_price)].title",
        ) as string[]
      ).sort(),
    ).toEqual(["1984", "Animal Farm"]);
    expect(
      (doc.JSONPath(`$.project.tasks[?(@.assignee in ["amy"])]`) as { title: string }[])
        .map((t) => t.title)
        .sort(),
    ).toEqual(["Finalize keynote deck", "Storyboard slides"]);
    expect(
      (doc.JSONPath(`$.drafts[?(@.title contains "slide")]`) as { title: string }[])
        .map((d) => d.title)
        .sort(),
    ).toEqual(["slide qa checklist", "slide walkthrough"]);
    expect(
      (doc.JSONPath(`$.todos[?(@.status == "done")]`) as { title: string }[]).map(
        (t) => t.title,
      ),
    ).toEqual(["Wire up auth", "Ship launch blog"]);
  });

  test("RFC 9535 existence, missing/null semantics, unparenthesized filters, and functions", () => {
    const doc = buildBookDoc(runtime);

    expect(doc.JSONPath("$.store.books[?@.isbn].title")).toEqual([
      "1984",
      "Brave New World",
      "Fahrenheit 451",
    ]);
    expect(doc.JSONPath("$.store.books[?(!@.isbn)].title")).toEqual([
      "Animal Farm",
      "The Great Gatsby",
      "To Kill a Mockingbird",
      "The Catcher in the Rye",
      "Lord of the Flies",
      "Pride and Prejudice",
      "The Hobbit",
    ]);
    // RFC 9535: existence test is true even when field value is null or false.
    expect(doc.JSONPath("$.store.books[?@.price].title")).toHaveLength(10);
    expect(doc.JSONPath("$.store.books[?(!@.price)].title")).toEqual([]);
    expect(doc.JSONPath("$.store.books[?@.available].title")).toHaveLength(10);
    expect(doc.JSONPath("$.store.books[?($.store.nonexistent)].title")).toEqual([]);

    // Missing / mismatched-type comparisons always yield false, including !=.
    expect(doc.JSONPath("$.store.books[?(@.missing == null)].title")).toEqual([]);
    expect(doc.JSONPath("$.store.books[?(@.missing != null)].title")).toEqual([]);
    expect(doc.JSONPath("$.store.books[?(@.price != null)].title")).toEqual([]);
    expect(doc.JSONPath("$.store.books[?(@.missing != '1984')].title")).toEqual([]);
    expect(doc.JSONPath("$.store.books[?(@.missing == @.also_missing)].title")).toEqual(
      [],
    );
    expect(doc.JSONPath("$.store.books[?(@.price in 'notlist')].title")).toEqual([]);
    expect(doc.JSONPath("$.store.books[?(1 in [1, 2])].title")).toHaveLength(10);
    expect(doc.JSONPath("$.store.books[?(@.price == 10.0)].title")).toEqual([
      "1984",
      "The Catcher in the Rye",
    ]);
    expect(
      doc.JSONPath("$.store.books[?(@.price == 10.0000000000000001)].title"),
    ).toEqual(["1984", "The Catcher in the Rye"]);

    // Standard functions: count, length, value, and unimplemented match/search.
    expect(doc.JSONPath("$.store.books[?length(@.title) == 4].title")).toEqual([]);
    expect(doc.JSONPath("$.store.books[?length(value(@.title)) == 4].title")).toEqual([
      "1984",
    ]);
    expect(doc.JSONPath("$.store.books[?length('1984') == 4].title")).toHaveLength(10);
    expect(doc.JSONPath("$.store.books[?length('é') == 2].title")).toHaveLength(10);
    expect(doc.JSONPath("$.store.books[?value(@.title) == '1984'].title")).toEqual([
      "1984",
    ]);
    expect(doc.JSONPath("$.store.books[?count(@.title) == 1].title")).toHaveLength(10);
    expect(() => doc.JSONPath("$.store.books[?match(@.title, '1984')]")).toThrow(
      /match\(\)/u,
    );
    expect(() => doc.JSONPath("$.store.books[?search(@.title, '1984')]")).toThrow(
      /search\(\)/u,
    );

    // Unquoted numeric dot segments are syntax errors; numeric keys do not index lists.
    expect(() => doc.JSONPath("$.store.books.0")).toThrow(/expected member name/iu);
    expect(doc.JSONPath("$.store.books['0']")).toEqual([]);

    // Quoted keys with special characters & escaped quotes.
    const special = new runtime.LoroDoc();
    const book = special
      .getMap("store")
      .setContainer("book-with-dash", new runtime.LoroMap());
    book.set("price-$10", "cheap");
    book.set('quote-"k"', "quoted");
    special.commit();
    expect(special.JSONPath("$['store']['book-with-dash']['price-$10']")).toEqual([
      "cheap",
    ]);
    expect(special.JSONPath(`$['store']['book-with-dash']['quote-"k"']`)).toEqual([
      "quoted",
    ]);
    expect(special.JSONPath(`$['store']['book-with-dash']["quote-\\"k\\""]`)).toEqual([
      "quoted",
    ]);
    expect(special.JSONPath("$['store']['book-with-dash']['price-$10']")).toEqual([
      "cheap",
    ]);

    // Tree limitations match Rust.
    const treeDoc = new runtime.LoroDoc();
    const tree = treeDoc.getTree("outline");
    tree.createNode().data.set("label", "root");
    treeDoc.commit();
    expect(treeDoc.JSONPath("$.outline")).toHaveLength(1);
    expect(treeDoc.JSONPath("$.outline[0]")).toEqual([]);
    expect(() => treeDoc.JSONPath("$.outline[-1]")).toThrow(/tree length/iu);
    expect(() => treeDoc.JSONPath("$.outline[*]")).toThrow(/tree traversal/iu);
    expect(() => treeDoc.JSONPath("$..label")).toThrow(/tree traversal/iu);

    // Root container filter returns matching handlers, even when empty roots exist.
    const rootDoc = new runtime.LoroDoc();
    rootDoc.setHideEmptyRootContainers(true);
    rootDoc.getMap("empty");
    rootDoc.getMap("m").set("b", Uint8Array.from([1, 2]));
    rootDoc.commit();
    expect(rootDoc.JSONPath("$[*]")).toHaveLength(2);
    expect(rootDoc.JSONPath("$[?@.b]")).toHaveLength(1);
    expect(rootDoc.JSONPath("$")).toEqual([{ m: { b: Uint8Array.from([1, 2]) } }]);
  });

  test("rejects invalid RFC 9535 syntax, escapes, types, and deep nesting", () => {
    const doc = buildBookDoc(runtime);
    const invalid = [
      "store",
      "$.store.book-dash",
      "$.store.books[01]",
      "$.store.books[-0]",
      "$.store.books[9007199254740992]",
      "$['\\é']",
      `$["\\'"]`,
      `$['\\"']`,
      "$['\\uD800']",
      "$['\\uDC00']",
      "$['\n']",
      "$.store.books[?(true)]",
      "$.store.books[?count(@.title)]",
      "$.store.books[?length(@.title)]",
      "$.store.books[?value(@.title)]",
      "$.store.books[?length((@.a)) == 1]",
      "$.store.books[?count((@.a)) == 1]",
      "$.store.books[?value((@.a)) == 1]",
      "$.store.books[?unknown(@.a)]",
      "$.store.books[?@.a[*] == 1]",
      `$[?${"(".repeat(300)}@.a${")".repeat(300)}]`,
      `$[?@.a == ${"[".repeat(300)}1${"]".repeat(300)}]`,
    ];
    for (const q of invalid) {
      expect(() => doc.JSONPath(q)).toThrow(/Invalid JSONPath/u);
    }
  });

  test("subscribeJsonpath coalesces per commit, handles unparenthesized filters, and ignores text-only deeper diffs", () => {
    const doc = buildBookDoc(runtime);
    let hits = 0;
    const unsub = doc.subscribeJsonpath("$.store.books[0].title", () => {
      hits += 1;
    });

    const store = doc.getMap("store");
    const books = store.get("books") as Record<string, unknown>[];
    books[0] = { ...books[0], title: "Nineteen Eighty-Four" };
    books[0] = { ...books[0], title: "1984 (second)" };
    store.set("books", books);
    doc.commit();
    expect(hits).toBe(1);

    unsub();
    books[0] = { ...books[0], title: "1984 (third)" };
    store.set("books", books);
    doc.commit();
    expect(hits).toBe(1);

    let filterHits = 0;
    const unsubFilter = doc.subscribeJsonpath("$.store.books[?@.available].title", () => {
      filterHits += 1;
    });
    const list = doc.getList("items");
    const item = list.insertContainer(0, new runtime.LoroMap());
    item.set("available", true);
    doc.commit();
    expect(filterHits).toBe(0);

    books[0] = { ...books[0], available: false };
    store.set("books", [...books]);
    doc.commit();
    expect(filterHits).toBe(1);
    unsubFilter();

    const textDoc = new runtime.LoroDoc();
    const note = textDoc.getText("note");
    note.insert(0, "a");
    textDoc.commit();
    let textHits = 0;
    const unsubText = textDoc.subscribeJsonpath("$.note.child", () => {
      textHits += 1;
    });
    note.insert(1, "b");
    textDoc.commit();
    expect(textHits).toBe(0);
    unsubText();
  });
});
