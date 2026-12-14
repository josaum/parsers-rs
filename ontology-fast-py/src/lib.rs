//! Bytes-only Python binding for the canonical RDF/Turtle ontology reader.
//!
//! Thin projections of `ontology-fast-core`: `parse_triples` for the frozen text
//! contract, `parse_terms` and `parse_terms_with_prefixes` for the lossless term
//! view (with arena-interned `PyString` reuse), `parse_terms_batch` for parallel
//! multi-document parsing, `FrozenGraph` / `parse_frozen_graph` /
//! `parse_frozen_graphs` for Rust-indexed SPO/POS queries, `query` for the
//! routing core's `(subject, predicate, object)` lookup, and `prefixes` for the
//! document's own declarations. Nothing here promotes assurance: parsing
//! preserves structure, and the rows are unsigned.
//!
//! Every parse runs with the GIL released: the input is an immutable `bytes`
//! object borrowed for the call, and the core touches no Python state, so other
//! Python threads keep running while a large module is read.
//!
//! Refusals raise `OntologyContractError` (a `ValueError`) or one of its two
//! subclasses, chosen from the core's stable error code, never from the message.
//! All pure logic — limits, pattern selection, the code itself — lives in
//! `ontology-fast-core`, where a Rust test can reach it; this crate links as a
//! Python extension and holds only the conversion to and from Python objects.

use std::collections::BTreeMap;

use ontology_fast_core::{
    declared_prefixes, parse_frozen_graph as core_parse_frozen_graph, parse_frozen_graphs_parallel,
    parse_turtle, parse_turtle_compact, parse_turtle_compact_parallel, CompactObject,
    CompactTriple, FrozenGraph as CoreFrozenGraph, OntologyError, OntologyLimits, StringArena,
};
use pyo3::{
    create_exception,
    exceptions::PyValueError,
    prelude::*,
    types::{PyBytes, PyDict, PyList, PySequence, PyString, PyTuple},
};

create_exception!(
    ontology_fast,
    OntologyContractError,
    PyValueError,
    "The reader refused the document. Subclasses name a malformed document and \
     an exceeded budget; raised as itself, a term cannot be rendered without \
     inventing structure the document lacks."
);
create_exception!(
    ontology_fast,
    OntologySyntaxError,
    OntologyContractError,
    "The bytes are not a valid UTF-8 Turtle document."
);
create_exception!(
    ontology_fast,
    OntologyResourceError,
    OntologyContractError,
    "The document exceeded a source-byte or statement budget."
);

/// Raise the exception type the core's stable code names, carrying that code.
fn ontology_error(py: Python<'_>, error: &OntologyError) -> PyErr {
    let message = error.to_string();
    let raised = match error {
        OntologyError::Syntax(_) => OntologySyntaxError::new_err(message),
        OntologyError::ResourceLimit { .. } => OntologyResourceError::new_err(message),
        OntologyError::TripleTerm { .. }
        | OntologyError::BaseDirection { .. }
        | OntologyError::NamedGraph(_) => OntologyContractError::new_err(message),
    };
    // Best effort: an exception that cannot take the attribute is still the
    // right exception, and failing here would mask the refusal being reported.
    let _ = raised.value(py).setattr("code", error.code());
    raised
}

/// Convert interned `CompactTriple` rows into Python 6-tuples, allocating each
/// unique `PyString` in `arena` once and sharing references across every triple.
fn compact_to_py_terms(
    py: Python<'_>,
    arena: &StringArena,
    triples: &[CompactTriple],
) -> PyResult<Py<PyList>> {
    let py_strings: Vec<Py<PyAny>> = arena
        .strings()
        .iter()
        .map(|s| PyString::new(py, s).into_any().unbind())
        .collect();
    let empty = PyString::new(py, "").into_any().unbind();
    let k_iri = PyString::new(py, "iri").into_any().unbind();
    let k_blank = PyString::new(py, "blank").into_any().unbind();
    let k_literal = PyString::new(py, "literal").into_any().unbind();
    let none = py.None();

    let get = |id: u32| -> Py<PyAny> {
        py_strings
            .get(id as usize)
            .map_or_else(|| empty.clone_ref(py), |obj| obj.clone_ref(py))
    };

    let mut rows: Vec<Py<PyTuple>> = Vec::with_capacity(triples.len());
    for triple in triples {
        let (object, kind, datatype, language) = match triple.object {
            CompactObject::Iri(id) => (
                get(id),
                k_iri.clone_ref(py),
                none.clone_ref(py),
                none.clone_ref(py),
            ),
            CompactObject::Blank(id) => (
                get(id),
                k_blank.clone_ref(py),
                none.clone_ref(py),
                none.clone_ref(py),
            ),
            CompactObject::Literal {
                value,
                datatype,
                language,
            } => (
                get(value),
                k_literal.clone_ref(py),
                datatype.map_or_else(|| none.clone_ref(py), get),
                language.map_or_else(|| none.clone_ref(py), get),
            ),
        };
        rows.push(
            PyTuple::new(
                py,
                [
                    get(triple.subject),
                    get(triple.predicate),
                    object,
                    kind,
                    datatype,
                    language,
                ],
            )?
            .unbind(),
        );
    }
    Ok(PyList::new(py, rows)?.unbind())
}

fn prefixes_to_py_dict(
    py: Python<'_>,
    declared: &BTreeMap<String, String>,
) -> PyResult<Py<PyDict>> {
    let dict = PyDict::new(py);
    for (prefix, namespace) in declared {
        dict.set_item(prefix, namespace)?;
    }
    Ok(dict.unbind())
}

/// One `(value, kind, datatype, language)` object tuple returned by `FrozenGraph`.
type ObjectRow<'a> = (&'a str, &'static str, Option<&'a str>, Option<&'a str>);

/// One `(term, value, kind, datatype, language)` pair tuple returned by `FrozenGraph`.
type PairObjectRow<'a> = (
    &'a str,
    &'a str,
    &'static str,
    Option<&'a str>,
    Option<&'a str>,
);

fn compact_object_fields(arena: &StringArena, object: CompactObject) -> ObjectRow<'_> {
    match object {
        CompactObject::Iri(id) => (arena.resolve(id), "iri", None, None),
        CompactObject::Blank(id) => (arena.resolve(id), "blank", None, None),
        CompactObject::Literal {
            value,
            datatype,
            language,
        } => (
            arena.resolve(value),
            "literal",
            datatype.map(|id| arena.resolve(id)),
            language.map(|id| arena.resolve(id)),
        ),
    }
}

fn collect_py_bytes<'py>(sources: &Bound<'py, PySequence>) -> PyResult<Vec<Bound<'py, PyBytes>>> {
    let len = sources.len()?;
    let mut borrowed = Vec::with_capacity(len);
    for item in sources.try_iter()? {
        let item = item?;
        let bytes = item.cast_into::<PyBytes>()?;
        borrowed.push(bytes);
    }
    Ok(borrowed)
}

/// Immutable, interned, SPO/POS-indexed RDF graph held in Rust memory.
#[pyclass(frozen, module = "ontology_fast")]
#[derive(Debug)]
struct FrozenGraph {
    inner: CoreFrozenGraph,
}

#[pymethods]
impl FrozenGraph {
    fn __len__(&self) -> usize {
        self.inner.len()
    }

    /// Declared prefix table captured in the same parse pass.
    fn prefixes(&self, py: Python<'_>) -> PyResult<Py<PyDict>> {
        prefixes_to_py_dict(py, self.inner.prefixes())
    }

    /// Object 4-tuples `(value, kind, datatype, language)` for `(subject, predicate, ?)`.
    fn objects(&self, py: Python<'_>, subject: &str, predicate: &str) -> PyResult<Py<PyList>> {
        let arena = self.inner.arena();
        let rows: Vec<ObjectRow<'_>> = self
            .inner
            .objects(subject, predicate)
            .into_iter()
            .map(|obj| compact_object_fields(arena, obj))
            .collect();
        Ok(PyList::new(py, rows)?.unbind())
    }

    /// `(predicate, value, kind, datatype, language)` 5-tuples for `(subject, ?, ?)`.
    fn predicate_objects(&self, py: Python<'_>, subject: &str) -> PyResult<Py<PyList>> {
        let arena = self.inner.arena();
        let triples = self.inner.triples();
        let rows: Vec<PairObjectRow<'_>> = self
            .inner
            .by_subject(subject)
            .iter()
            .map(|&ord| {
                let t = triples[ord as usize];
                let (val, kind, dt, lang) = compact_object_fields(arena, t.object);
                (arena.resolve(t.predicate), val, kind, dt, lang)
            })
            .collect();
        Ok(PyList::new(py, rows)?.unbind())
    }

    /// Subject strings matching `(?, predicate, object)` (or all subjects with `predicate` when `object` is `None`).
    #[pyo3(signature = (predicate, object=None, *, kind="iri", datatype=None, language=None))]
    fn subjects(
        &self,
        py: Python<'_>,
        predicate: &str,
        object: Option<&str>,
        kind: &str,
        datatype: Option<&str>,
        language: Option<&str>,
    ) -> PyResult<Py<PyList>> {
        let arena = self.inner.arena();
        let rows: Vec<&str> = match object {
            Some(obj) => self
                .inner
                .subjects_for_object(predicate, obj, kind, datatype, language)
                .into_iter()
                .map(|sid| arena.resolve(sid))
                .collect(),
            None => {
                let triples = self.inner.triples();
                self.inner
                    .by_predicate(predicate)
                    .iter()
                    .map(|&ord| arena.resolve(triples[ord as usize].subject))
                    .collect()
            }
        };
        Ok(PyList::new(py, rows)?.unbind())
    }

    /// `(subject, value, kind, datatype, language)` 5-tuples for `(?, predicate, ?)`.
    fn subject_objects(&self, py: Python<'_>, predicate: &str) -> PyResult<Py<PyList>> {
        let arena = self.inner.arena();
        let triples = self.inner.triples();
        let rows: Vec<PairObjectRow<'_>> = self
            .inner
            .by_predicate(predicate)
            .iter()
            .map(|&ord| {
                let t = triples[ord as usize];
                let (val, kind, dt, lang) = compact_object_fields(arena, t.object);
                (arena.resolve(t.subject), val, kind, dt, lang)
            })
            .collect();
        Ok(PyList::new(py, rows)?.unbind())
    }

    /// True if the exact `(subject, predicate, object)` triple is in this graph.
    #[pyo3(signature = (subject, predicate, object, *, kind="iri", datatype=None, language=None))]
    fn contains(
        &self,
        subject: &str,
        predicate: &str,
        object: &str,
        kind: &str,
        datatype: Option<&str>,
        language: Option<&str>,
    ) -> bool {
        self.inner
            .contains_triple(subject, predicate, object, kind, datatype, language)
    }

    /// Materialize every triple as interned 6-tuples `(subject, predicate, object, kind, datatype, language)`.
    fn to_terms(&self, py: Python<'_>) -> PyResult<Py<PyList>> {
        compact_to_py_terms(py, self.inner.arena(), self.inner.triples())
    }
}

/// Return every triple as a `(subject, predicate, object)` text tuple.
///
/// Terms render through the document's own `@prefix` declarations, `rdf:type`
/// renders as `a`, and a literal renders as its lexical form. A blank node
/// renders as a document-scoped `_:label`, identical on every parse of the same
/// bytes. RDF 1.2 triple terms raise `OntologyContractError` rather than being
/// rendered into an artefact of this implementation.
#[pyfunction]
#[pyo3(signature = (source, *, max_source_bytes=None, max_statements=None))]
fn parse_triples(
    py: Python<'_>,
    source: &Bound<'_, PyBytes>,
    max_source_bytes: Option<usize>,
    max_statements: Option<usize>,
) -> PyResult<Py<PyList>> {
    let limits = OntologyLimits::with_overrides(max_source_bytes, max_statements);
    let bytes = source.as_bytes();
    let ontology = py
        .detach(|| parse_turtle(bytes, limits))
        .map_err(|error| ontology_error(py, &error))?;

    let rows: Vec<Py<PyTuple>> = ontology
        .triples()
        .iter()
        .map(|triple| {
            PyTuple::new(
                py,
                [
                    triple.subject.as_str(),
                    triple.predicate.as_str(),
                    triple.object.as_str(),
                ],
            )
            .map(Bound::unbind)
        })
        .collect::<PyResult<_>>()?;
    Ok(PyList::new(py, rows)?.unbind())
}

/// Return every triple in the lossless term view.
///
/// Each row is a `(subject, predicate, object, kind, datatype, language)`
/// tuple. IRIs are full, never abbreviated, and `rdf:type` stays a full IRI.
/// `kind` is `"iri"`, `"blank"`, or `"literal"`; a blank node renders a
/// document-scoped `_:label`, identical on every parse of the same bytes. For a literal, `datatype` is the
/// datatype IRI of a typed literal and `language` the lowercased language tag;
/// both are `None` for a simple literal and for IRI or blank-node objects.
///
/// A literal written `"..."^^xsd:string` reads as a simple literal: RDF 1.2
/// Concepts §3.3 makes it the same term, while rdflib keeps the datatype. That
/// is a recorded contract difference, not a parse failure. Literals carrying
/// an RDF 1.2 base direction, RDF 1.2 triple terms, and named graphs are
/// refused with `OntologyContractError`.
#[pyfunction]
#[pyo3(signature = (source, *, max_source_bytes=None, max_statements=None))]
fn parse_terms(
    py: Python<'_>,
    source: &Bound<'_, PyBytes>,
    max_source_bytes: Option<usize>,
    max_statements: Option<usize>,
) -> PyResult<Py<PyList>> {
    let limits = OntologyLimits::with_overrides(max_source_bytes, max_statements);
    let bytes = source.as_bytes();
    let compact = py
        .detach(|| parse_turtle_compact(bytes, limits))
        .map_err(|error| ontology_error(py, &error))?;
    compact_to_py_terms(py, &compact.arena, &compact.triples)
}

/// Return both the lossless term view and declared prefixes from a single Turtle parse.
#[pyfunction]
#[pyo3(signature = (source, *, max_source_bytes=None, max_statements=None))]
fn parse_terms_with_prefixes(
    py: Python<'_>,
    source: &Bound<'_, PyBytes>,
    max_source_bytes: Option<usize>,
    max_statements: Option<usize>,
) -> PyResult<(Py<PyList>, Py<PyDict>)> {
    let limits = OntologyLimits::with_overrides(max_source_bytes, max_statements);
    let bytes = source.as_bytes();
    let compact = py
        .detach(|| parse_turtle_compact(bytes, limits))
        .map_err(|error| ontology_error(py, &error))?;
    let rows = compact_to_py_terms(py, &compact.arena, &compact.triples)?;
    let pfx = prefixes_to_py_dict(py, &compact.prefixes)?;
    Ok((rows, pfx))
}

/// Parse a sequence of Turtle documents concurrently in Rust, returning
/// `[(terms, prefixes), ...]` in exact input order.
#[pyfunction]
#[pyo3(signature = (sources, *, max_source_bytes=None, max_statements=None))]
fn parse_terms_batch(
    py: Python<'_>,
    sources: &Bound<'_, PySequence>,
    max_source_bytes: Option<usize>,
    max_statements: Option<usize>,
) -> PyResult<Py<PyList>> {
    let limits = OntologyLimits::with_overrides(max_source_bytes, max_statements);
    let borrowed = collect_py_bytes(sources)?;
    let slices: Vec<&[u8]> = borrowed.iter().map(|b| b.as_bytes()).collect();
    let parsed = py
        .detach(|| parse_turtle_compact_parallel(&slices, limits))
        .map_err(|error| ontology_error(py, &error))?;
    let mut out: Vec<(Py<PyList>, Py<PyDict>)> = Vec::with_capacity(parsed.len());
    for compact in &parsed {
        let rows = compact_to_py_terms(py, &compact.arena, &compact.triples)?;
        let pfx = prefixes_to_py_dict(py, &compact.prefixes)?;
        out.push((rows, pfx));
    }
    Ok(PyList::new(py, out)?.unbind())
}

/// Parse one Turtle document into an immutable Rust-backed [`FrozenGraph`].
#[pyfunction]
#[pyo3(signature = (source, *, max_source_bytes=None, max_statements=None))]
fn parse_frozen_graph(
    py: Python<'_>,
    source: &Bound<'_, PyBytes>,
    max_source_bytes: Option<usize>,
    max_statements: Option<usize>,
) -> PyResult<FrozenGraph> {
    let limits = OntologyLimits::with_overrides(max_source_bytes, max_statements);
    let bytes = source.as_bytes();
    let inner = py
        .detach(|| core_parse_frozen_graph(bytes, limits))
        .map_err(|error| ontology_error(py, &error))?;
    Ok(FrozenGraph { inner })
}

/// Parse a sequence of Turtle documents concurrently into Rust-backed [`FrozenGraph`] instances.
#[pyfunction]
#[pyo3(signature = (sources, *, max_source_bytes=None, max_statements=None))]
fn parse_frozen_graphs(
    py: Python<'_>,
    sources: &Bound<'_, PySequence>,
    max_source_bytes: Option<usize>,
    max_statements: Option<usize>,
) -> PyResult<Vec<FrozenGraph>> {
    let limits = OntologyLimits::with_overrides(max_source_bytes, max_statements);
    let borrowed = collect_py_bytes(sources)?;
    let slices: Vec<&[u8]> = borrowed.iter().map(|b| b.as_bytes()).collect();
    let graphs = py
        .detach(|| parse_frozen_graphs_parallel(&slices, limits))
        .map_err(|error| ontology_error(py, &error))?;
    Ok(graphs
        .into_iter()
        .map(|inner| FrozenGraph { inner })
        .collect())
}

/// Return the document's own prefix declarations as `{prefix: namespace}`.
///
/// The table is the Turtle parser's, so `@prefix` and SPARQL-style `PREFIX`
/// both declare and a directive-looking line inside a literal does not. A
/// prefix bound twice reports its final binding. A document that does not
/// parse, or exceeds `max_source_bytes`, is refused exactly as `parse_triples`
/// refuses it.
#[pyfunction]
#[pyo3(signature = (source, *, max_source_bytes=None))]
fn prefixes(
    py: Python<'_>,
    source: &Bound<'_, PyBytes>,
    max_source_bytes: Option<usize>,
) -> PyResult<Py<PyDict>> {
    let limits = OntologyLimits::with_overrides(max_source_bytes, None);
    let bytes = source.as_bytes();
    let declared = py
        .detach(|| declared_prefixes(bytes, limits))
        .map_err(|error| ontology_error(py, &error))?;
    let dict = PyDict::new(py);
    for (prefix, namespace) in declared {
        dict.set_item(prefix, namespace)?;
    }
    Ok(dict.unbind())
}

/// Answer the routing core's `(s, p, o)` patterns over one parsed document.
///
/// Each pattern is a 3-tuple whose entries are a term string or `None` for a
/// wildcard. A pattern with no bound position is refused: matching everything
/// is a scan, not a lookup, and callers that want every triple should ask for
/// them once instead of per pattern.
#[pyfunction]
#[pyo3(signature = (source, patterns, *, max_source_bytes=None, max_statements=None))]
fn query(
    py: Python<'_>,
    source: &Bound<'_, PyBytes>,
    patterns: &Bound<'_, PyList>,
    max_source_bytes: Option<usize>,
    max_statements: Option<usize>,
) -> PyResult<Py<PyList>> {
    let limits = OntologyLimits::with_overrides(max_source_bytes, max_statements);
    let bytes = source.as_bytes();
    let ontology = py
        .detach(|| parse_turtle(bytes, limits))
        .map_err(|error| ontology_error(py, &error))?;
    let index = ontology.index();
    let triples = ontology.triples();

    let mut rows: Vec<Py<PyTuple>> = Vec::new();
    for pattern in patterns.iter() {
        let pattern = pattern.cast::<PyTuple>()?;
        if pattern.len() != 3 {
            return Err(PyValueError::new_err(
                "each pattern must be a (subject, predicate, object) tuple",
            ));
        }
        let subject: Option<String> = pattern.get_item(0)?.extract()?;
        let predicate: Option<String> = pattern.get_item(1)?.extract()?;
        let object: Option<String> = pattern.get_item(2)?.extract()?;
        if subject.is_none() && predicate.is_none() && object.is_none() {
            return Err(PyValueError::new_err(
                "a pattern must bind at least one position",
            ));
        }
        for ordinal in index.select(subject.as_deref(), predicate.as_deref(), object.as_deref()) {
            let triple = &triples[ordinal as usize];
            rows.push(
                PyTuple::new(
                    py,
                    [
                        triple.subject.as_str(),
                        triple.predicate.as_str(),
                        triple.object.as_str(),
                    ],
                )?
                .unbind(),
            );
        }
    }
    Ok(PyList::new(py, rows)?.unbind())
}

#[pymodule]
fn _native(module: &Bound<'_, PyModule>) -> PyResult<()> {
    module.add("__version__", env!("CARGO_PKG_VERSION"))?;
    let py = module.py();
    module.add(
        "OntologyContractError",
        py.get_type::<OntologyContractError>(),
    )?;
    module.add("OntologySyntaxError", py.get_type::<OntologySyntaxError>())?;
    module.add(
        "OntologyResourceError",
        py.get_type::<OntologyResourceError>(),
    )?;
    module.add_class::<FrozenGraph>()?;
    module.add_function(wrap_pyfunction!(parse_triples, module)?)?;
    module.add_function(wrap_pyfunction!(parse_terms, module)?)?;
    module.add_function(wrap_pyfunction!(parse_terms_with_prefixes, module)?)?;
    module.add_function(wrap_pyfunction!(parse_terms_batch, module)?)?;
    module.add_function(wrap_pyfunction!(parse_frozen_graph, module)?)?;
    module.add_function(wrap_pyfunction!(parse_frozen_graphs, module)?)?;
    module.add_function(wrap_pyfunction!(prefixes, module)?)?;
    module.add_function(wrap_pyfunction!(query, module)?)?;
    Ok(())
}
