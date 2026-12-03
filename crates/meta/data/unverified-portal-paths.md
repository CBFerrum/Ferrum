# Portal paths not ending at an identity field

A portal rule reaches its holders' records through `created_by` and identity fields only (A11 2.3.1 rule 12). The rows
below are portal rules of apps' packages whose `via` still ends at an address field: they keep loading, and only they.
This list only shrinks (`scripts/identity_paths.py --check`, in local and app CI): an app's API slice moves its paths
onto identity fields, and the lead's pin removes their rows.

| package | role | entity | via |
|---|---|---|---|
| education | Family | Fees | `student.guardians.email` |
| education | Family | ProgramEnrollment | `student.guardians.email` |
| education | Family | ReportCard | `student.guardians.email` |
| education | Family | Student | `guardians.email` |
| education | Family | StudentAttendance | `student.guardians.email` |
| healthcare | Patient Portal | Appointment | `patient.email` |
| healthcare | Patient Portal | Patient | `email` |
| healthcare | Patient Portal | PatientConsent | `patient.email` |
| itsm | IT Self Service | CatalogRequest | `caller_email` |
| itsm | IT Self Service | Incident | `caller_email` |
| itsm | IT Self Service | ItNote | `incident.caller_email` |
| itsm | IT Self Service | ItNote | `request.caller_email` |
| projects | Project Client | Project | `customer.proj_portal_people.email` |
| projects | Project Client | Task | `project.customer.proj_portal_people.email` |
| projects | Project Client | Timesheet | `portal_project.customer.proj_portal_people.email` |
