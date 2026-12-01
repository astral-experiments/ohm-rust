use std::fs;

use rustc_data_structures::sync::par_join;
use rustc_middle::dep_graph::{DepGraph, WorkProductMap};
use rustc_middle::query::on_disk_cache;
use rustc_middle::ty::TyCtxt;
use rustc_serialize::Encodable as RustcEncodable;
use rustc_serialize::opaque::FileEncoder;
use rustc_session::{IncrCompSession, Session};
use tracing::debug;

use super::data::*;
use super::fs::*;
use super::{clean, file_format, rdr_hashes};
use crate::assert_dep_graph::assert_dep_graph;
use crate::diagnostics;

/// Saves and writes the [`DepGraph`] to the file system.
///
/// This function saves both the dep-graph and the query result cache,
/// and drops the result cache.
///
/// This function should only run after all queries have completed.
/// Trying to execute a query afterwards would attempt to read the result cache we just dropped.
pub(crate) fn save_dep_graph(tcx: TyCtxt<'_>) {
    debug!("save_dep_graph()");
    tcx.dep_graph.with_ignore(|| {
        let sess = tcx.sess;
        if sess.opts.incremental.is_none() {
            return;
        }
        // This is going to be deleted in finalize_session_directory, so let's not create it.
        if sess.dcx().has_errors_or_delayed_bugs().is_some() {
            return;
        }

        let incr_comp_session = tcx.incr_comp_session.unwrap();
        let query_cache_path = query_cache_path(incr_comp_session);
        let dep_graph_path = dep_graph_path(incr_comp_session);
        let staging_dep_graph_path = staging_dep_graph_path(incr_comp_session);

        sess.time("assert_dep_graph", || assert_dep_graph(tcx));
        sess.time("check_clean", || clean::check_clean_annotations(tcx));
        sess.time("check_rdr_hashes", || rdr_hashes::check_rdr_test_attrs(tcx));

        par_join(
            move || {
                sess.time("incr_comp_persist_dep_graph", || {
                    if let Err(err) = fs::rename(&staging_dep_graph_path, &dep_graph_path) {
                        sess.dcx().emit_err(diagnostics::MoveDepGraph {
                            from: &staging_dep_graph_path,
                            to: &dep_graph_path,
                            err,
                        });
                    }
                });
            },
            move || {
                // We execute this after `incr_comp_persist_dep_graph` for the serial compiler
                // to catch any potential query execution writing to the dep graph.
                sess.time("incr_comp_persist_result_cache", || {
                    // The on-disk cache struct is always present in incremental mode,
                    // even if there was no previous session.
                    let on_disk_cache = tcx.query_system.on_disk_cache.as_ref().unwrap();

                    // For every green dep node that has a disk-cached value from the
                    // previous session, retain its value in this session's cache.
                    // Promotion either loads the value for re-encoding or carries its
                    // serialized bytes forward with their original decoding context.
                    //
                    // This reads data from the previous session, so it needs to happen
                    // before dropping the mmap.
                    //
                    tcx.dep_graph.exec_cache_promotions(tcx);
                    let promotion = on_disk_cache.take_query_cache_promotion();

                    // Encoding allocations can load retained queries, such as the codegen
                    // attributes of a referenced static. Keep the old cache readable until
                    // serialization finishes, then release its mappings before replacing it.
                    let staging_query_cache_path = query_cache_path.with_extension("tmp");
                    file_format::save_in(
                        sess,
                        staging_query_cache_path.clone(),
                        "query cache",
                        |encoder| {
                            tcx.sess.time("incr_comp_serialize_result_cache", || {
                                on_disk_cache::OnDiskCache::serialize(tcx, encoder, promotion)
                            })
                        },
                    );
                    on_disk_cache.close_serialized_data_mmap();
                    if let Err(err) = fs::rename(&staging_query_cache_path, &query_cache_path) {
                        sess.dcx().emit_fatal(diagnostics::WriteNew {
                            name: "query cache",
                            path: query_cache_path,
                            err,
                        });
                    }
                });
            },
        );
    })
}

/// Saves the work product index.
pub fn save_work_product_index(
    sess: &Session,
    incr_comp_session: Option<&IncrCompSession>,
    dep_graph: &DepGraph,
    new_work_products: WorkProductMap,
) {
    if sess.opts.incremental.is_none() {
        return;
    }
    // This is going to be deleted in finalize_session_directory, so let's not create it
    if sess.dcx().has_errors().is_some() {
        return;
    }

    debug!("save_work_product_index()");
    dep_graph.assert_ignored();
    let path = work_products_path(incr_comp_session.unwrap());
    file_format::save_in(sess, path, "work product index", |mut e| {
        encode_work_product_index(&new_work_products, &mut e);
        e.finish()
    });

    // Check that we did not delete one of the current work-products:
    debug_assert!({
        new_work_products.items().all(|(_, wp)| {
            wp.saved_files
                .items()
                .all(|(_, path)| in_incr_comp_dir_sess(incr_comp_session.unwrap(), path).exists())
        })
    });
}

fn encode_work_product_index(work_products: &WorkProductMap, encoder: &mut FileEncoder<'_>) {
    let serialized_products: Vec<_> = work_products
        .to_sorted_stable_ord()
        .into_iter()
        .map(|(id, work_product)| SerializedWorkProduct {
            id: *id,
            work_product: work_product.clone(),
        })
        .collect();

    serialized_products.encode(encoder)
}
