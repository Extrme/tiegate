//! Information reports: values a peer sends without being asked. TASE.2 sends
//! the reports of its transfer sets this way.
//!
//! A running association decodes them and hands them out through
//! [`Connection::reports`](crate::connection::Connection::reports), a bounded
//! channel apart from the answers to requests.

use tase2_ber::Tag;

use crate::MmsError;
use crate::pdu::Service;
use crate::variable::{AccessResult, Variables, access_results, encode_access_result};

pub(crate) const INFORMATION_REPORT: u32 = 0;

#[derive(Debug, Clone, PartialEq)]
pub struct InformationReport {
    /// What the values belong to: a named list, or variables one by one.
    pub variables: Variables,
    /// One for each variable, in order. For a named list, the order of its
    /// members.
    pub results: Vec<AccessResult>,
}

pub fn report_service(report: &InformationReport) -> Service {
    Service::constructed(INFORMATION_REPORT, |writer| {
        report.variables.encode(writer);
        writer.constructed(Tag::context(0).constructed(), |writer| {
            for result in &report.results {
                encode_access_result(writer, result);
            }
        });
    })
}

/// Reads the report in an unconfirmed service. Another unconfirmed service is
/// an error.
pub fn parse_report(service: &Service) -> Result<InformationReport, MmsError> {
    if service.number != INFORMATION_REPORT {
        return Err(MmsError::Protocol(format!(
            "unconfirmed service {} is no information report",
            service.number
        )));
    }
    let mut fields = service.parameters()?;
    let variables = Variables::decode(&fields.read()?)?;
    let results = fields.expect(Tag::context(0).constructed())?;
    let results = access_results(results.children()?)?;
    fields.finish()?;
    // With names given, a count that differs leaves no telling which value is
    // whose.
    if let Variables::Each(names) = &variables
        && names.len() != results.len()
    {
        return Err(MmsError::Protocol(format!(
            "a report names {} variables and carries {} values",
            names.len(),
            results.len()
        )));
    }
    Ok(InformationReport { variables, results })
}
