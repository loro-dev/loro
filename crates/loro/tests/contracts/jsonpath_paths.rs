#![cfg(feature = "jsonpath")]

use crate::common::{assert_jp_sorted, assert_jp_strs, expect_list, peer, results_json};
use loro::{
    loro_value, ContainerTrait, ExportMode, Index, LoroDoc, LoroList, LoroMap, LoroValue, ToJson,
};
use pretty_assertions::assert_eq;
use serde_json::json;
use std::sync::{
    atomic::{AtomicUsize, Ordering},
    Arc,
};

fn build_catalog_doc() -> anyhow::Result<LoroDoc> {
    let doc = peer(97);

    let catalog = doc.get_map("catalog");
    let books = catalog.insert_container("books", LoroList::new())?;

    for (idx, (title, author, price, available)) in [
        ("1984", "George Orwell", Some(10), true),
        ("Animal Farm", "George Orwell", Some(6), true),
        ("Brave New World", "Aldous Huxley", Some(12), false),
        ("Fahrenheit 451", "Ray Bradbury", None, true),
        ("Pride and Prejudice", "Jane Austen", Some(7), true),
    ]
    .into_iter()
    .enumerate()
    {
        let book = books.insert_container(idx, LoroMap::new())?;
        book.insert("title", title)?;
        book.insert("author", author)?;
        book.insert("price", price.map_or(LoroValue::Null, LoroValue::from))?;
        book.insert("available", available)?;
    }

    let featured_authors = catalog.insert_container("featured_authors", LoroList::new())?;
    featured_authors.push("George Orwell")?;
    featured_authors.push("Jane Austen")?;
    catalog.insert("featured_author", "George Orwell")?;
    catalog.insert("min_price", 9)?;

    let special_keys = catalog.insert_container("special keys", LoroMap::new())?;
    for (k, v) in [
        ("spaced key", "space"),
        ("quote'key", "single quote"),
        ("line\nbreak", "line break"),
        ("emoji \u{1F600}", "smile"),
    ] {
        special_keys.insert(k, v)?;
    }

    let departments = catalog.insert_container("departments", LoroList::new())?;
    for (idx, (dept_name, item_name, done, priority)) in
        [("ops", "audit", false, 1), ("eng", "release", true, 3)]
            .into_iter()
            .enumerate()
    {
        let dept = departments.insert_container(idx, LoroMap::new())?;
        dept.insert("name", dept_name)?;
        let items = dept.insert_container("items", LoroList::new())?;
        let item = items.insert_container(0, LoroMap::new())?;
        item.insert("name", item_name)?;
        item.insert("done", done)?;
        item.insert("priority", priority)?;
    }

    doc.commit();
    Ok(doc)
}

#[test]
fn jsonpath_recursive_descent_wildcard_union_and_slices_follow_contract() -> anyhow::Result<()> {
    let doc = build_catalog_doc()?;

    assert_jp_sorted(
        &doc,
        "$.catalog..author",
        &[
            "Aldous Huxley",
            "George Orwell",
            "George Orwell",
            "Jane Austen",
            "Ray Bradbury",
        ],
    );
    assert_eq!(doc.jsonpath("$.catalog.*")?.len(), 6);

    for (query, expected) in [
        (
            "$.catalog.books[*].title",
            &[
                "1984",
                "Animal Farm",
                "Brave New World",
                "Fahrenheit 451",
                "Pride and Prejudice",
            ][..],
        ),
        (
            "$.catalog.books[4,2,0].title",
            &["Pride and Prejudice", "Brave New World", "1984"],
        ),
        (
            "$.catalog.books[-2:].title",
            &["Fahrenheit 451", "Pride and Prejudice"],
        ),
        (
            "$.catalog.books[0:5:2].title",
            &["1984", "Brave New World", "Pride and Prejudice"],
        ),
        (
            "$.catalog.books[4:0:-2].title",
            &["Pride and Prejudice", "Brave New World"],
        ),
    ] {
        assert_jp_strs(&doc, query, expected);
    }

    for (query, expected) in [
        (
            "$.catalog['featured_author','min_price']",
            json!(["George Orwell", 9]),
        ),
        (
            "$['catalog']['special keys']['quote\\'key']",
            json!(["single quote"]),
        ),
        (
            "$.catalog[\"special keys\"][\"line\\nbreak\"]",
            json!(["line break"]),
        ),
    ] {
        assert_eq!(results_json(doc.jsonpath(query)?), expected, "{query}");
    }
    assert!(doc.jsonpath("$.catalog.books[2:2].title")?.is_empty());

    Ok(())
}

#[test]
fn jsonpath_filters_cover_root_and_current_refs_for_bool_null_number_and_string_values(
) -> anyhow::Result<()> {
    let doc = build_catalog_doc()?;

    for (query, expected) in [
        (
            "$.catalog.books[?(@.author == $.catalog.featured_author && @.available == true)].title",
            &["1984", "Animal Farm"][..],
        ),
        (
            "$.catalog.books[?(@.author in $.catalog.featured_authors)].title",
            &["1984", "Animal Farm", "Pride and Prejudice"],
        ),
        ("$.catalog.books[?(@.price == null)].title", &["Fahrenheit 451"]),
        (
            "$.catalog.books[?(@.price >= $.catalog.min_price)].title",
            &["1984", "Brave New World"],
        ),
        (
            "$.catalog.books[?(@.title contains 'Farm')].title",
            &["Animal Farm"],
        ),
    ] {
        assert_jp_strs(&doc, query, expected);
    }

    Ok(())
}

#[test]
fn jsonpath_filter_functions_literals_and_empty_path_results_follow_contract() -> anyhow::Result<()>
{
    let doc = build_catalog_doc()?;

    for (query, expected) in [
        (
            "$.catalog.books[?(count(@.isbn) == 0)].title",
            &[
                "1984",
                "Animal Farm",
                "Brave New World",
                "Fahrenheit 451",
                "Pride and Prejudice",
            ][..],
        ),
        (
            "$.catalog.books[?(length(value(@.title)) > 10)].title",
            &[
                "Animal Farm",
                "Brave New World",
                "Fahrenheit 451",
                "Pride and Prejudice",
            ],
        ),
        (
            "$.catalog.books[?(value(@.author) in ['George Orwell', 'Ray Bradbury'])].title",
            &["1984", "Animal Farm", "Fahrenheit 451"],
        ),
        (
            "$.catalog.books[?(@.price in [null, 6, 12])].title",
            &["Animal Farm", "Brave New World", "Fahrenheit 451"],
        ),
        (
            "$.catalog.books[?(@.available != false && @.title >= 'F')].title",
            &["Fahrenheit 451", "Pride and Prejudice"],
        ),
    ] {
        assert_jp_strs(&doc, query, expected);
    }

    for empty in [
        "$.catalog.books[?(@.missing == $.catalog.missing)].title",
        "$.catalog.books[?(@.price in $.catalog.missing)].title",
    ] {
        assert!(doc.jsonpath(empty)?.is_empty(), "{empty}");
    }

    Ok(())
}

#[test]
fn jsonpath_comparison_matrix_and_value_function_follow_contract() -> anyhow::Result<()> {
    let doc = build_catalog_doc()?;
    let records = doc.get_list("records");
    let flags = records.insert_container(0, LoroMap::new())?;
    flags.insert("truthy_string", "non-empty")?;
    flags.insert("empty_string", "")?;
    flags.insert("truthy_int", 7)?;
    flags.insert("zero_int", 0)?;
    flags.insert("truthy_float", 1.5)?;
    flags.insert("zero_float", 0.0)?;
    flags.insert("truthy_bool", true)?;
    flags.insert("false_bool", false)?;
    flags.insert("null_value", LoroValue::Null)?;
    flags
        .insert_container("list", LoroList::new())?
        .push("item")?;
    flags.insert_container("empty_list", LoroList::new())?;
    flags
        .insert_container("map", LoroMap::new())?
        .insert("key", "value")?;
    flags.insert_container("empty_map", LoroMap::new())?;
    doc.commit();

    for query in [
        "$.records[?(value(@.truthy_string) == 'non-empty')].truthy_string",
        "$.records[?(value(@.empty_string) == '')].truthy_string",
        "$.records[?(value(@.truthy_int) == 7)].truthy_string",
        "$.records[?(value(@.zero_int) == 0)].truthy_string",
        "$.records[?(value(@.truthy_float) == 1.5)].truthy_string",
        "$.records[?(value(@.zero_float) == 0.0)].truthy_string",
        "$.records[?(value(@.truthy_bool) == true)].truthy_string",
        "$.records[?(value(@.false_bool) == false)].truthy_string",
        "$.records[?(value(@.null_value) == null)].truthy_string",
        "$.records[?(length(value(@.list)) == 1)].truthy_string",
        "$.records[?(length(value(@.empty_list)) == 0)].truthy_string",
        "$.records[?(length(value(@.map)) == 1)].truthy_string",
        "$.records[?(length(value(@.empty_map)) == 0)].truthy_string",
    ] {
        assert_eq!(
            results_json(doc.jsonpath(query)?),
            json!(["non-empty"]),
            "{query}"
        );
    }

    assert_eq!(
        results_json(doc.jsonpath("$.catalog.books[?(value(@.title) == '1984')]")?),
        json!([{
            "title": "1984",
            "author": "George Orwell",
            "price": 10,
            "available": true,
        }])
    );

    let all_books = [
        "1984",
        "Animal Farm",
        "Brave New World",
        "Fahrenheit 451",
        "Pride and Prejudice",
    ];
    for (query, expected) in [
        (
            "$.catalog.books[?(count(@.title) == 1)].title",
            &all_books[..],
        ),
        ("$.catalog.books[?(value(@.*) == null)].title", &all_books),
        (
            "$.catalog.books[?(@.price != 10 && @.price <= 7)].title",
            &["Animal Farm", "Pride and Prejudice"],
        ),
        (
            "$.catalog.books[?(@.price < 10.5 && @.price >= 6)].title",
            &["1984", "Animal Farm", "Pride and Prejudice"],
        ),
        (
            "$.catalog.books[?(@.title <= 'Animal Farm')].title",
            &["1984", "Animal Farm"],
        ),
        (
            "$.catalog.books[?(@.title > 'F')].title",
            &["Fahrenheit 451", "Pride and Prejudice"],
        ),
        (
            "$.catalog.books[?(@.available != true)].title",
            &["Brave New World"],
        ),
        ("$.catalog.books[?(@.author == @.author)].title", &all_books),
        (
            "$.catalog.books[?(length(value(@)) == 4)].title",
            &all_books,
        ),
    ] {
        assert_jp_strs(&doc, query, expected);
    }
    assert!(doc
        .jsonpath("$.catalog.books[?(@.missing == 1)].title")?
        .is_empty());

    Ok(())
}

#[test]
fn jsonpath_root_wildcards_negative_indexes_and_scalar_paths_follow_contract() -> anyhow::Result<()>
{
    let doc = build_catalog_doc()?;

    assert_eq!(doc.jsonpath("$.*")?.len(), 1);
    assert_eq!(
        results_json(doc.jsonpath("$.catalog.books[-1].title")?),
        json!(["Pride and Prejudice"])
    );
    assert_eq!(
        results_json(doc.jsonpath("$.catalog.books[::-2].title")?),
        json!(["Pride and Prejudice", "Brave New World", "1984"])
    );
    for empty in [
        "$.catalog.books[-99].title",
        "$.catalog.featured_author[0]",
        "$.catalog.featured_authors.title",
        "$.catalog.books[99:120].title",
    ] {
        assert!(doc.jsonpath(empty)?.is_empty(), "{empty}");
    }

    Ok(())
}

#[test]
fn jsonpath_queries_json_values_embedded_in_containers_follow_contract() -> anyhow::Result<()> {
    let doc = build_catalog_doc()?;
    doc.get_map("catalog").insert(
        "inline",
        loro_value!({
            "records": [
                {"name": "alpha", "score": 1, "enabled": true},
                {"name": "beta", "score": 2, "enabled": false},
                {"name": "gamma", "score": 3, "enabled": true}
            ],
            "nested": {
                "flags": [true, false],
                "label": "embedded"
            },
            "empty": []
        }),
    )?;
    doc.commit();

    for (query, expected) in [
        (
            "$.catalog.inline.records[*].name",
            json!(["alpha", "beta", "gamma"]),
        ),
        ("$.catalog.inline.records[-1].score", json!([3])),
        (
            "$.catalog.inline.records[?(@.score >= 2)].name",
            json!(["beta", "gamma"]),
        ),
        (
            "$.catalog.inline.records[?(@.enabled == true)].name",
            json!(["alpha", "gamma"]),
        ),
        ("$.catalog.inline.nested.flags[0]", json!([true])),
        (
            "$.catalog.inline.nested[?(@ == 'embedded')]",
            json!(["embedded"]),
        ),
    ] {
        assert_eq!(results_json(doc.jsonpath(query)?), expected, "{query}");
    }
    assert!(doc.jsonpath("$.catalog.inline.empty[*]")?.is_empty());

    let replica = LoroDoc::new();
    replica.import(&doc.export(ExportMode::all_updates())?)?;
    assert_eq!(
        results_json(replica.jsonpath("$.catalog.inline.records[1:].name")?),
        json!(["beta", "gamma"])
    );

    Ok(())
}

fn assert_nested_item(doc: &LoroDoc) -> anyhow::Result<()> {
    assert_eq!(
        results_json(doc.jsonpath("$.catalog.departments[0].items[1].name")?),
        json!(["ship"])
    );
    let nested = doc.jsonpath("$.catalog.departments[0].items[1]")?;
    let container = nested[0]
        .as_container()
        .expect("nested container should exist");
    let path = doc
        .get_path_to_container(&container.id())
        .expect("nested container should still be attached");
    assert_eq!(path.last().map(|(_, index)| index), Some(&Index::Seq(1)));
    Ok(())
}

#[test]
fn jsonpath_nested_subscriptions_follow_deep_paths_and_roundtrip_cleanly() -> anyhow::Result<()> {
    let doc = build_catalog_doc()?;

    let hits = Arc::new(AtomicUsize::new(0));
    let hits_ref = Arc::clone(&hits);
    let sub = doc.subscribe_jsonpath(
        "$.catalog.departments[*].items[*].name",
        Arc::new(move || {
            hits_ref.fetch_add(1, Ordering::SeqCst);
        }),
    )?;

    let departments = expect_list(doc.get_map("catalog").get("departments").unwrap());
    let ops = departments
        .get(0)
        .unwrap()
        .into_container()
        .unwrap()
        .into_map()
        .unwrap();
    let ops_items = expect_list(ops.get("items").unwrap());
    let new_item = ops_items.insert_container(1, LoroMap::new())?;
    new_item.insert("name", "ship")?;
    new_item.insert("done", false)?;
    new_item.insert("priority", 2)?;
    doc.commit();

    assert!(hits.load(Ordering::SeqCst) >= 1);

    let nested = doc.jsonpath("$.catalog.departments[0].items[1]")?;
    assert_eq!(nested.len(), 1);
    let nested_container = nested[0].as_container().expect("expected nested container");
    let path = doc
        .get_path_to_container(&nested_container.id())
        .expect("nested container should still be attached");
    assert_eq!(path.last().map(|(_, index)| index), Some(&Index::Seq(1)));
    assert_eq!(
        doc.get_by_path(&[
            Index::Key("catalog".into()),
            Index::Key("departments".into()),
            Index::Seq(0),
            Index::Key("items".into()),
            Index::Seq(1),
            Index::Key("name".into()),
        ])
        .expect("nested path should resolve")
        .get_deep_value()
        .to_json_value(),
        json!("ship")
    );

    let snapshot = LoroDoc::from_snapshot(&doc.export(ExportMode::Snapshot)?)?;
    assert_nested_item(&snapshot)?;

    let replica = LoroDoc::new();
    replica.import(&doc.export(ExportMode::all_updates())?)?;
    assert_nested_item(&replica)?;

    sub.unsubscribe();
    let hits_after_unsubscribe = hits.load(Ordering::SeqCst);
    new_item.insert("name", "ship v2")?;
    doc.commit();
    assert_eq!(hits.load(Ordering::SeqCst), hits_after_unsubscribe);

    Ok(())
}

#[test]
fn jsonpath_invalid_syntax_and_type_errors_are_reported() -> anyhow::Result<()> {
    let doc = build_catalog_doc()?;

    for invalid in [
        "catalog.books",
        "$.catalog.books[",
        "$.catalog.books[?(@.price <)]",
        "$.catalog.books[9223372036854775808]",
        "$.catalog.books[?count(1)]",
        "$.catalog.books[?count(@.title, @.author)]",
        "$.catalog.books[?foo(@.title)]",
        "$.catalog.books[?(@.title == $.catalog.books[*].title)]",
    ] {
        assert!(
            doc.jsonpath(invalid).is_err(),
            "{invalid} should be rejected"
        );
    }

    Ok(())
}
